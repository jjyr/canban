use super::*;

pub fn render(
    ui: Ui,
    draft: Signal<Draft>,
    reading: Reading,
    is_embedded: bool,
) -> impl IntoElement {
    let body = proxy(draft, false);
    let editing = computed(move || draft.with(|d| d.editing));
    let github = ui
        .current_card()
        .is_some_and(|c| c.github_issue().is_some());
    let id = untracked(|| ui.card_id());
    let seen = stored(ui.draft_submit.task_submit.get_untracked());
    let task_surface_active = computed(move || {
        if is_embedded {
            let sidebar_board_open = ui.files.sidebar_open.get()
                && ui.files.workbench_tab.get() == crate::files::sidebar::WorkbenchTab::Board;
            if !sidebar_board_open {
                return false;
            }
            let main_on_card = matches!(ui.page.get().as_str(), "card" | "review");
            ui.files.sidebar_focused.get() || !main_on_card
        } else {
            matches!(ui.page.get().as_str(), "card" | "review")
                && ui.card_id() == ui.card.get()
                && !ui.files.sidebar_focused.get()
        }
    });
    let already_on_conversation = computed(move || {
        let pane = ui.focused_pane();
        if pane.page.get() != "chats" {
            return false;
        }
        let cid = ui.card_id();
        if cid.is_empty() {
            return false;
        }
        let tid = pane.chats.selected_thread.get();
        ui.snapshot
            .with(|s| crate::chats::state::card_for_thread(s, &tid).is_some_and(|c| c.id == cid))
    });
    effect({
        let id = id.clone();
        move || {
            let ticket = ui.draft_submit.task_submit.get();
            if seen.replace(ticket) != ticket
                && editing.get_untracked()
                && task_surface_active.get_untracked()
                && ui.utility_bar.popup.get_untracked().is_empty()
                && !ui.overlays.quick_open.get_untracked()
                && !ui.overlays.native_modal.get_untracked()
            {
                save_card(ui, id.clone(), draft);
            }
        }
    });
    effect(move || {
        if editing.get()
            && task_surface_active.get()
            && ui.overlays.editing_comment.get().is_none()
            && ui.utility_bar.popup.get().is_empty()
            && !ui.overlays.quick_open.get()
            && !ui.overlays.native_modal.get()
        {
            on_key_with(
                crate::commands::shortcuts::SUBMIT_KEY,
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    ..Default::default()
                },
                move |_| ui.draft_submit.task_submit.update(|n| *n += 1),
            );
            on_key_with(
                "escape",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    ..Default::default()
                },
                move |_| {
                    if !ui.has_blocking_overlay() && ui.overlays.open_popovers.get_untracked() == 0
                    {
                        draft.update(|d| d.editing = false);
                    }
                },
            );
        }
    });
    let archived = computed(move || ui.current_card().is_none_or(|c| c.archived_at.is_some()));
    let syncing_id = id.clone();
    let card_syncing = computed(move || ui.is_entity_mutating(&syncing_id));
    effect(move || {
        if archived.get() && draft.with_untracked(|d| d.editing) {
            draft.update(|d| d.editing = false);
        }
    });
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_2()
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_2()
                .child(muted("Description"))
                .child(when(move || card_syncing.get(), move || muted("Saving…")))
                .child(view().flex_1().min_w(px(0.)))
                .child(when(
                    move || !already_on_conversation.get(),
                    move || {
                        compact_action("Open Conversation →", Variant::Secondary, move |_| {
                            let cid = ui.card_id();
                            if !cid.is_empty() {
                                super::open_conversation(ui, &cid);
                            }
                        })
                    },
                ))
                .child(
                    compact_action(
                        if github { "Edit local context" } else { "Edit" },
                        Variant::Quiet,
                        move |_| {
                            if is_embedded {
                                ui.files.sidebar_focused.set(true);
                            }
                            draft.update(|d| d.editing = true);
                            reading.top();
                        },
                    )
                    .disabled(move || editing.get() || archived.get() || card_syncing.get()),
                ),
        )
        .child(dynamic(move || {
            if editing.get() {
                let paste = id.clone();
                let height = signal(280.);
                effect(move || height.set(if ui.card_standalone.get() { 520. } else { 280. }));
                let current = task_surface_active;
                let title = title_proxy(draft);
                let (_title_editor, title_view) = crate::editor::title(
                    ui,
                    title,
                    computed(move || draft.with(|d| d.project_id.clone())),
                    current,
                    false,
                    move || github,
                    {
                        let id = id.clone();
                        move || save_card(ui, id.clone(), draft)
                    },
                );
                let (editor, body_view) = crate::editor::body(
                    ui,
                    body,
                    computed(move || draft.with(|d| d.project_id.clone())),
                    current,
                    height,
                    true,
                    {
                        let id = id.clone();
                        move || save_card(ui, id.clone(), draft)
                    },
                );
                editor.on_paste_files({
                    let card = id.clone();
                    move |files, uris| {
                        super::attachments::add(
                            ui,
                            draft,
                            card.clone(),
                            files,
                            super::attachments::paths(&uris),
                            false,
                        )
                    }
                });
                return view()
                    .gap_2()
                    .child(title_view)
                    .child(body_view)
                    .child(super::attachments::controls(
                        ui, draft, editor, false, paste,
                    ))
                    .child(crate::editor::draft_status(
                        ui,
                        format!("card:{}", id),
                        draft,
                    ))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                compact_action("Save", Variant::Primary, {
                                    let id = id.clone();
                                    move |_| save_card(ui, id.clone(), draft)
                                })
                                .disabled(move || {
                                    card_syncing.get()
                                        || ui.is_method_pending("card.update")
                                        || draft.with(|d| d.title.trim().is_empty())
                                        || super::attachments::busy(draft, false)
                                }),
                            )
                            .child(compact_action("Close", Variant::Quiet, move |_| {
                                draft.update(|d| d.editing = false)
                            })),
                    )
                    .into_element();
            }
            let github_desc_model = computed(move || {
                let c = ui.current_card()?;
                let source = c.github_issue()?;
                let cached = ui.index.with(|idx| {
                    idx.github_issue(&c.project_id, source.repository_id, source.issue_id)
                        .map(|issue| issue.body.clone())
                });
                Some((cached, source.url.clone(), !c.body.trim().is_empty()))
            });
            let show_empty_body_prompt = computed(move || {
                ui.current_card()
                    .is_some_and(|c| c.body.trim().is_empty() && c.github_issue().is_none())
            });
            let card_body = computed(move || ui.current_card().map(|c| c.body).unwrap_or_default());
            view()
                .gap_2()
                .child(dynamic(move || {
                    let Some((cached, issue_url, has_local_body)) = github_desc_model.get() else {
                        return view().into_element();
                    };
                    let mut area = view().gap_2();
                    if let Some(issue_body) = cached {
                        area = area.child(super::markdown(ui, move || issue_body.clone()));
                    } else {
                        let mut fallback_row = view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(muted("GitHub description unavailable").text_size(px(12.5)));
                        if !issue_url.trim().is_empty() {
                            let url = issue_url.clone();
                            fallback_row = fallback_row.child(compact_action(
                                "Open in GitHub ↗",
                                Variant::Quiet,
                                move |_| crate::github::open_url(ui, url.clone()),
                            ));
                        }
                        area = area.child(fallback_row);
                    }
                    if has_local_body {
                        area = area.child(muted("Local context"));
                    }
                    area.into_element()
                }))
                .child(dynamic(move || {
                    if show_empty_body_prompt.get() {
                        if archived.get() {
                            return muted("—").into_element();
                        }
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(muted("—"))
                            .child(compact_action("+ Add", Variant::Quiet, move |_| {
                                if is_embedded {
                                    ui.files.sidebar_focused.set(true);
                                }
                                draft.update(|d| d.editing = true);
                                reading.top();
                            }))
                            .into_element();
                    }
                    super::markdown(ui, move || card_body.get()).into_element()
                }))
                .child(crate::github::references::panel(ui))
                .into_element()
        }))
        .child(when(
            move || draft.with(|d| !d.error.is_empty()),
            move || {
                view()
                    .gap_2()
                    .child(notice(move || draft.get().error, Tone::Danger))
                    .child(muted("Saved remotely · local draft preserved"))
                    .child(
                        crate::editor::reader(ui, move || {
                            ui.current_card().map(|c| c.body).unwrap_or_default()
                        })
                        .max_h(px(220.)),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(compact_action(
                                "Keep draft",
                                Variant::Secondary,
                                move |_| {
                                    if let Some(c) = ui.current_card() {
                                        draft.update(|d| {
                                            if github {
                                                d.title = c.title.clone();
                                            }
                                            d.base_title = c.title;
                                            d.base_body = c.body;
                                            d.revision = c.revision;
                                            d.error.clear();
                                        });
                                    }
                                },
                            ))
                            .child(compact_action("Discard", Variant::Secondary, move |_| {
                                if let Some(c) = ui.current_card() {
                                    draft.update(|d| {
                                        let saved = Draft::card(&c);
                                        d.title = saved.title;
                                        d.body = saved.body;
                                        d.base_title = saved.base_title;
                                        d.base_body = saved.base_body;
                                        d.revision = saved.revision;
                                        d.error.clear();
                                    });
                                }
                            })),
                    )
            },
        ))
}
