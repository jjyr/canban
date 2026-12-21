//! In-app dialogs for closing dirty tabs and saving untitled remote files.
use super::*;

fn close_confirm_dialog(ui: Ui) -> impl IntoElement {
    dynamic(move || {
        let Some(prompt) = ui.files.close_prompt().get() else {
            return view().into_element();
        };
        let doc = ui
            .files
            .docs
            .with_untracked(|docs| docs.get(&prompt.key).cloned());
        let Some(doc) = doc else {
            return view().into_element();
        };

        let dismiss = move || {
            ui.files.close_prompt().set(None);
            if let Some(api) = doc.editor.api::<EditorApi>() {
                api.focus();
            }
        };
        let save_key = prompt.key.clone();
        let save_doc = doc.clone();
        let save_remaining = prompt.remaining.clone();
        let discard_key = prompt.key.clone();
        let discard_remaining = prompt.remaining.clone();
        let saving_doc = doc.clone();
        let title = format!("Save changes to {}?", prompt.key.display_name());

        let body = panel()
            .w(px(380.))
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
                        "Close confirmation dialog",
                        move |_| dismiss(),
                    )),
            )
            .child(
                view()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(
                        action("Cancel", Variant::Quiet, move |_| dismiss())
                            .accessibility_label("Cancel closing tab"),
                    )
                    .child(
                        action("Discard", Variant::Danger, move |_| {
                            ui.files.close_prompt().set(None);
                            force_close_tab(ui, &discard_key);
                            request_close_tabs(ui, discard_remaining.clone());
                        })
                        .accessibility_label("Discard changes and close tab")
                        .disabled(move || saving_doc.saving.get()),
                    )
                    .child(
                        action("Save", Variant::Primary, move |_| {
                            ui.files.close_prompt().set(None);
                            save_then_close(
                                ui,
                                save_key.clone(),
                                save_doc.clone(),
                                Some(save_remaining.clone()),
                            );
                        })
                        .accessibility_label("Save and close tab")
                        .disabled(move || doc.saving.get()),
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
            .into_element()
    })
}

fn save_as_dialog(ui: Ui) -> impl IntoElement {
    when(
        move || ui.files.save_as_dialog().with(Option::is_some),
        move || {
            let Some(initial) = ui.files.save_as_dialog().get_untracked() else {
                return view().into_element();
            };
            let Some(doc) = ui
                .files
                .docs
                .with_untracked(|docs| docs.get(&initial.key).cloned())
            else {
                ui.owner.run(|| {
                    set_timeout(std::time::Duration::ZERO, move || {
                        let _ = ui.files.save_as_dialog().try_set(None);
                    });
                });
                return view().into_element();
            };
            let path_input = signal(initial.path);
            let input_ref = element_ref();
            let scope_text = scope_label_untracked(ui, &doc.scope);

            let dismiss = move || {
                ui.files.save_as_dialog().set(None);
                if let Some(api) = doc.editor.api::<EditorApi>() {
                    api.focus();
                }
            };

            let submit = move || {
                let Some(state) = ui.files.save_as_dialog().get_untracked() else {
                    return;
                };
                let Some(current_doc) = ui
                    .files
                    .docs
                    .with_untracked(|docs| docs.get(&state.key).cloned())
                else {
                    ui.files.save_as_dialog().set(None);
                    return;
                };
                if current_doc.saving.get_untracked() {
                    return;
                }
                let target = path_input.get_untracked().trim().to_owned();
                if target.is_empty() {
                    return;
                }
                let overwrite = state.overwrite_confirm_path.is_some();
                perform_save_as(
                    ui,
                    state.key,
                    current_doc,
                    target,
                    overwrite,
                    state.close_after,
                    true,
                );
            };
            let enter = submit;

            let body = panel()
                .w(px(440.))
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
                        .child(label("Save File").font_weight(FontWeight::SEMIBOLD))
                        .child(chrome_button(
                            Icon::Close,
                            "Close Save As dialog",
                            move |_| dismiss(),
                        )),
                )
                .child(muted(scope_text).truncate())
                .child(
                    bound_field(
                        move || path_input.get(),
                        move |next| {
                            if path_input.with_untracked(|cur| cur != next) {
                                path_input.set(next.to_owned());
                                ui.files.save_as_dialog().update(|slot| {
                                    if let Some(state) = slot {
                                        state.path = next.to_owned();
                                        state.error.clear();
                                        state.overwrite_confirm_path = None;
                                    }
                                });
                            }
                        },
                        "File path",
                    )
                    .element_ref(&input_ref)
                    .label("Save As path")
                    .auto_focus(true)
                    .on_submit(move |_: &str| enter()),
                )
                .child(when(
                    move || {
                        ui.files.save_as_dialog().with(|s| {
                            s.as_ref()
                                .is_some_and(|d| d.overwrite_confirm_path.is_some())
                        })
                    },
                    move || {
                        notice(
                            move || {
                                ui.files.save_as_dialog().with(|s| {
                                    s.as_ref()
                                        .and_then(|d| d.overwrite_confirm_path.as_ref())
                                        .map(|path| format!("{path} already exists."))
                                        .unwrap_or_default()
                                })
                            },
                            Tone::Attention,
                        )
                    },
                ))
                .child(when(
                    move || {
                        ui.files
                            .save_as_dialog()
                            .with(|s| s.as_ref().is_some_and(|d| !d.error.is_empty()))
                    },
                    move || {
                        notice(
                            move || {
                                ui.files.save_as_dialog().with(|s| {
                                    s.as_ref().map(|d| d.error.clone()).unwrap_or_default()
                                })
                            },
                            Tone::Danger,
                        )
                    },
                ))
                .child(
                    view()
                        .flex_row()
                        .justify_end()
                        .gap_2()
                        .child(
                            action("Cancel", Variant::Quiet, move |_| dismiss())
                                .accessibility_label("Cancel Save As"),
                        )
                        .child(
                            action(
                                move || {
                                    let overwrite = ui.files.save_as_dialog().with(|s| {
                                        s.as_ref()
                                            .is_some_and(|d| d.overwrite_confirm_path.is_some())
                                    });
                                    SharedString::from(if doc.saving.get() {
                                        "Saving…"
                                    } else if overwrite {
                                        "Overwrite"
                                    } else {
                                        "Save"
                                    })
                                },
                                Variant::Primary,
                                move |_| submit(),
                            )
                            .accessibility_label("Confirm Save As")
                            .disabled(move || {
                                doc.saving.get() || path_input.with(|p| p.trim().is_empty())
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
                .into_element()
        },
    )
}

pub(super) fn render(ui: Ui) -> impl IntoElement {
    view()
        .child(close_confirm_dialog(ui))
        .child(save_as_dialog(ui))
}
