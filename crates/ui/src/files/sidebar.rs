//! Window-owned source editor and workspace split.
use super::*;

pub(crate) fn toggle(ui: Ui) {
    let open = !ui.files.sidebar_open.get_untracked();
    ui.files.sidebar_open.set(open);
    if !open {
        ui.files.sidebar_focused.set(false);
        ui.files.open_epoch.update(|epoch| *epoch += 1);
    }
}

pub(crate) fn button(ui: Ui) -> impl IntoElement {
    chrome_button(Icon::Sidebar, "Toggle Editor Sidebar", move |_| toggle(ui))
}

pub(super) fn picker(ui: Ui) {
    let target = ui.focused_pane();
    show_picker(target);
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
    const MIN_EDITOR: f32 = 240.;
    let total = signal(0_f32);
    let preferred = signal(None::<f32>);
    let open = ui.files.sidebar_open;
    let mounted = signal(false);
    effect(move || {
        if open.get() && total.get() > 0. && preferred.get_untracked().is_none() {
            mounted.set(true);
            preferred.set(Some(total.get() / 3.));
        }
    });
    let min_editor = move || {
        if open.get() {
            MIN_EDITOR.min(total.get() / 2.)
        } else {
            0.
        }
    };
    let max_editor = move || {
        if !open.get() {
            return 0.;
        }
        // Reserve the left column and the middle viewer's minimum width.
        let workspace = match ui.page.get().as_str() {
            "card" if ui.card_terminal_open.get() => {
                56. + ui.card_terminal_width.get().max(540.) + 340.
            }
            "terminals" if ui.terminal_sidebar.get() => 56. + ui.terminal_width.get() + 300.,
            _ => 376.,
        };
        // Once the workspace needs its compact layout, let the divider use
        // the space freed by that layout as well.
        let available = total.get() - min_editor();
        let minimum = if workspace > available {
            376.
        } else {
            workspace
        };
        (total.get() - minimum).max(min_editor())
    };
    let width = move || {
        px(preferred
            .get()
            .unwrap_or_default()
            .clamp(min_editor(), max_editor()))
    };
    let editor_ref = element_ref();
    editor_ref.on_focus_in(move || ui.files.sidebar_focused.set(true));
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
            canban_ui_kit::split::horizontal_group("Resize Editor Sidebar")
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
                        .min_size(move || px(total.get() - max_editor()))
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
                        .min_size(move || px(min_editor()))
                        .max_size(move || px(max_editor()))
                        .fixed(move || !open.get())
                        .child(
                            view()
                                .element_ref(&editor_ref)
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(0.))
                                .overflow_hidden()
                                .style_when(move || !open.get(), |s| s.hidden())
                                .accessibility_elements_hidden(move || !open.get())
                                .on_press_down(move || ui.files.sidebar_focused.set(true))
                                .bg(BACKGROUND)
                                .child(when(move || mounted.get(), move || editor(ui))),
                        ),
                ),
        )
}

fn editor(ui: Ui) -> impl IntoElement {
    view()
        .flex_1()
        .min_w(px(0.))
        .child(
            view()
                .h(px(42.))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .border_b_1()
                .border_color(BORDER)
                .child(chrome(ui))
                .child(chrome_button(
                    Icon::Close,
                    "Hide Editor Sidebar",
                    move |_| toggle(ui),
                )),
        )
        .child(screen(ui))
}
