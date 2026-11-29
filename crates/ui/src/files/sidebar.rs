//! Window-owned source editor and horizontal overflow.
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
    use nsh_core::desktop::{WindowFrame, WindowMode};
    use nsh_core::element::desktop::{current_window, displays};
    let viewport = signal(0_f32);
    let main_width = signal(0_f32);
    let editor_width = signal(420_f32);
    let drag_start = stored(0_f32);
    let viewport_ref = element_ref();
    let editor_ref = element_ref();
    editor_ref.on_focus_in(move || ui.files.sidebar_focused.set(true));
    let window = current_window();
    let grown_by = stored(0_f32);
    let was_open = stored(false);
    let mounted = signal(false);
    effect(move || {
        let open = ui.files.sidebar_open.get();
        let width = editor_width.get();
        let available = viewport.get_untracked();
        if open && !was_open.get() {
            main_width.set(available);
            mounted.set(true);
        }
        was_open.replace(open);
        // Account only for the extension requested by this sidebar.
        let previous_growth = if open {
            grown_by.get()
        } else {
            grown_by.replace(0.)
        };
        untracked(|| {
            if let Some(state) = window.state()
                && state.mode == WindowMode::Normal
                && let Some(display) = displays().iter().find(|d| Some(d.id) == state.display)
            {
                let grow = if open {
                    let room = (display.visible_bounds.right() - state.bounds.right())
                        .0
                        .max(0.);
                    (width - previous_growth).min(room)
                } else {
                    -previous_growth
                };
                if grow.abs() >= 1. {
                    window.set_bounds(WindowFrame {
                        width: Some(state.bounds.size.width + px(grow)),
                        ..Default::default()
                    });
                }
                grown_by.replace(if open { previous_growth + grow } else { 0. });
            }
        });
    });
    let content_width = move || {
        if ui.files.sidebar_open.get() {
            main_width.get() + editor_width.get()
        } else {
            viewport.get()
        }
    };
    effect(move || {
        // Reveal the file even when the user scrolled back to the workspace.
        ui.files.selected.with(|_| ());
        let overflow = (content_width() - viewport.get()).max(0.);
        ui.spawn(async move {
            next_frame().await;
            viewport_ref.scroll_to(Point::new(px(overflow), px(0.)), false);
        });
    });
    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .on_layout(move |bounds: &Bounds<Points>| {
            if viewport.get_untracked() != bounds.size.width.0 {
                viewport.set(bounds.size.width.0);
            }
        })
        .child(
            scroll()
                .element_ref(&viewport_ref)
                .horizontal()
                .flex_1()
                .min_h(px(0.))
                .child(
                    view()
                        .flex_row()
                        .h_full()
                        .w(move || px(content_width()))
                        .child(view().flex_1().min_w(px(0.)).min_h(px(0.)).child(main))
                        .child(when(
                            move || mounted.get(),
                            move || {
                                let handle = nsh_base::resize_handle()
                                    .edge(nsh_base::HandleEdge::Leading)
                                    .accessibility_label("Resize Editor Sidebar")
                                    .on_drag_start(move || {
                                        drag_start.replace(editor_width.get_untracked());
                                    })
                                    .on_drag_move(move |offset: &Points| {
                                        editor_width.set(
                                            (drag_start.get() - offset.0)
                                                .clamp(240., viewport.get_untracked().max(240.)),
                                        );
                                    })
                                    .child(view().h_full().w(px(1.)).bg(BORDER));
                                view()
                                    .relative()
                                    .style_when(
                                        move || !ui.files.sidebar_open.get(),
                                        |s| s.hidden(),
                                    )
                                    .accessibility_elements_hidden(move || {
                                        !ui.files.sidebar_open.get()
                                    })
                                    .w(move || px(editor_width.get()))
                                    .flex_shrink_0()
                                    .flex_row()
                                    .bg(BACKGROUND)
                                    .element_ref(&editor_ref)
                                    .on_press_down(move || ui.files.sidebar_focused.set(true))
                                    .child(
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
                                            .child(screen(ui)),
                                    )
                                    .child(handle)
                            },
                        )),
                ),
        )
}
