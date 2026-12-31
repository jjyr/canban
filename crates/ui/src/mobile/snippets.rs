//! Mobile bottom sheet for Prompt Snippets (Composer 1-tap send/queue/insert/pin + Settings CRUD).

use super::{
    MobileState,
    chrome::{MOBILE_BODY, mobile_footnote, mobile_inline_button, section_header, trigger_haptic},
};
use crate::chats::state as chat_state;
use crate::presenter::Ui;
use canban_types::PromptSnippetScope;
use canban_ui_kit::{tokens::*, *};
use nsh_core::{Haptic, prelude::*};

pub(super) fn snippets_sheet_body(
    ui: Ui,
    state: MobileState,
    thread_id: Option<String>,
    project_id: Option<String>,
    initial_body: Option<String>,
) -> impl IntoElement {
    let search_query = signal(String::new());
    let creating = signal(initial_body.is_some());
    let editing_id: Signal<Option<String>> = signal(None);
    let editing_rev = signal(1_u64);
    let editing_project_id: Signal<Option<String>> = signal(project_id.clone());
    let new_title = signal(String::new());
    let new_body = signal(initial_body.unwrap_or_default());
    let default_scope = if project_id.is_some() {
        PromptSnippetScope::Project
    } else {
        PromptSnippetScope::Global
    };
    let new_scope = signal(default_scope);
    let new_pinned = signal(false);
    let form_error = signal(String::new());
    let saving = signal(false);

    let is_composer_mode = thread_id.is_some();
    let pid_for_filter = project_id.clone();
    let grouped = computed(move || {
        let q = search_query.get();
        ui.snapshot.with(|snap| {
            if is_composer_mode {
                crate::snippets::visible_snippets_for_context(
                    &snap.prompt_snippets,
                    pid_for_filter.as_deref(),
                    &q,
                )
            } else {
                let needle = q.trim().to_ascii_lowercase();
                let mut proj = Vec::new();
                let mut glob = Vec::new();
                for s in &snap.prompt_snippets {
                    let matches = needle.is_empty()
                        || s.title.to_ascii_lowercase().contains(&needle)
                        || s.body.to_ascii_lowercase().contains(&needle);
                    if !matches {
                        continue;
                    }
                    match s.scope {
                        PromptSnippetScope::Project => proj.push(s.clone()),
                        PromptSnippetScope::Global => glob.push(s.clone()),
                    }
                }
                crate::snippets::sort_snippets(&mut proj);
                crate::snippets::sort_snippets(&mut glob);
                (proj, glob)
            }
        })
    });

    let pid_for_reset = project_id.clone();
    let reset_form = std::rc::Rc::new(move || {
        let _ = editing_id.try_set(None);
        let _ = editing_rev.try_set(1);
        let _ = editing_project_id.try_set(pid_for_reset.clone());
        let _ = new_title.try_set(String::new());
        let _ = new_body.try_set(String::new());
        let _ = new_scope.try_set(default_scope);
        let _ = new_pinned.try_set(false);
        let _ = form_error.try_set(String::new());
        let _ = creating.try_set(false);
    });

    let reset_for_submit = reset_form.clone();
    let submit_form = std::rc::Rc::new(move || {
        if saving.get_untracked() {
            return;
        }
        let title = new_title.get_untracked();
        let body = new_body.get_untracked();
        let scope = new_scope.get_untracked();
        let pinned = new_pinned.get_untracked();
        let pid = if scope == PromptSnippetScope::Project {
            editing_project_id.get_untracked().or_else(|| {
                ui.snapshot
                    .with_untracked(|s| s.projects.first().map(|p| p.id.clone()))
            })
        } else {
            None
        };
        saving.set(true);
        form_error.set(String::new());
        let reset_ok = reset_for_submit.clone();
        if let Some(id) = editing_id.get_untracked() {
            let rev = editing_rev.get_untracked();
            crate::snippets::update_snippet(
                ui,
                crate::snippets::SnippetUpdateRequest {
                    id,
                    scope,
                    project_id: pid,
                    title,
                    body,
                    pinned,
                    expected_revision: rev,
                },
                move |res| {
                    let _ = saving.try_set(false);
                    match res {
                        Ok(_) => reset_ok(),
                        Err(err) => {
                            if !form_error.try_set(err.clone()) {
                                ui.notify_error(format!("Failed to save snippet: {err}"));
                            }
                        }
                    }
                },
            );
        } else {
            crate::snippets::create_snippet(ui, scope, pid, title, body, pinned, move |res| {
                let _ = saving.try_set(false);
                match res {
                    Ok(_) => reset_ok(),
                    Err(err) => {
                        if !form_error.try_set(err.clone()) {
                            ui.notify_error(format!("Failed to save snippet: {err}"));
                        }
                    }
                }
            });
        }
    });

    let has_project_choices = computed(move || {
        project_id.is_some() || (!is_composer_mode && ui.snapshot.with(|s| !s.projects.is_empty()))
    });
    let tid_for_save_draft = thread_id.clone();

    view()
        .w_full()
        .min_w(px(0.))
        .gap_3()
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    nsh_base::input()
                        .label("Search snippets")
                        .placeholder("Search snippets…")
                        .value(move || search_query.get())
                        .on_change(move |v: &str| search_query.set(v.to_owned()))
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(44.))
                        .px_3()
                        .rounded(px(RADIUS_MD))
                        .bg(INSET)
                        .text_size(px(MOBILE_BODY))
                        .text_color(TEXT),
                )
                .child(when(
                    move || {
                        is_composer_mode
                            && !creating.get()
                            && tid_for_save_draft.as_ref().is_some_and(|tid| {
                                ui.chats
                                    .composer
                                    .drafts_by_thread
                                    .with(|m| m.get(tid).is_some_and(|d| !d.trim().is_empty()))
                            })
                    },
                    {
                        let tid_sd = thread_id.clone();
                        let reset_sd = reset_form.clone();
                        move || {
                            let tid_sd = tid_sd.clone();
                            let reset_sd = reset_sd.clone();
                            mobile_inline_button("Save draft", Variant::Quiet, move |_| {
                                trigger_haptic(Haptic::Selection);
                                let draft_txt = tid_sd
                                    .as_ref()
                                    .and_then(|tid| {
                                        ui.chats
                                            .composer
                                            .drafts_by_thread
                                            .with_untracked(|m| m.get(tid).cloned())
                                    })
                                    .unwrap_or_default();
                                reset_sd();
                                new_body.set(draft_txt);
                                creating.set(true);
                            })
                        }
                    },
                ))
                .child({
                    let reset_new = reset_form.clone();
                    mobile_inline_button(
                        move || if creating.get() { "Cancel" } else { "+ New" },
                        Variant::Secondary,
                        move |_| {
                            trigger_haptic(Haptic::Selection);
                            if creating.get_untracked() {
                                reset_new();
                            } else {
                                reset_new();
                                creating.set(true);
                            }
                        },
                    )
                }),
        )
        .child(when(
            move || creating.get(),
            move || {
                view()
                    .w_full()
                    .py_2()
                    .gap_2()
                    .border_t_1()
                    .border_b_1()
                    .border_color(BORDER_SUBTLE)
                    .child(
                        nsh_base::input()
                            .label("Title")
                            .placeholder("Title")
                            .value(move || new_title.get())
                            .on_change(move |v: &str| new_title.set(v.to_owned()))
                            .w_full()
                            .min_h(px(44.))
                            .px_3()
                            .rounded(px(RADIUS_MD))
                            .bg(INSET)
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT),
                    )
                    .child(when(
                        move || has_project_choices.get(),
                        move || {
                            segmented()
                                .child(compact_segment(
                                    "Project",
                                    None,
                                    move || new_scope.get() == PromptSnippetScope::Project,
                                    move |_| {
                                        new_scope.set(PromptSnippetScope::Project);
                                        if editing_project_id.with_untracked(Option::is_none) {
                                            let first = ui.snapshot.with_untracked(|s| {
                                                s.projects.first().map(|p| p.id.clone())
                                            });
                                            editing_project_id.set(first);
                                        }
                                    },
                                ))
                                .child(compact_segment(
                                    "Global",
                                    None,
                                    move || new_scope.get() == PromptSnippetScope::Global,
                                    move |_| new_scope.set(PromptSnippetScope::Global),
                                ))
                        },
                    ))
                    .child(
                        nsh_base::input()
                            .label("Prompt text")
                            .placeholder("Prompt text")
                            .multiline(true)
                            .value(move || new_body.get())
                            .on_change(move |v: &str| new_body.set(v.to_owned()))
                            .w_full()
                            .min_h(px(88.))
                            .px_3()
                            .py_2()
                            .rounded(px(RADIUS_MD))
                            .bg(INSET)
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT),
                    )
                    .child(when(
                        move || !form_error.with(String::is_empty),
                        move || label(move || form_error.get()).text_xs().text_color(DANGER),
                    ))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child({
                                let reset_cancel = reset_form.clone();
                                mobile_inline_button("Cancel", Variant::Quiet, move |_| {
                                    trigger_haptic(Haptic::Selection);
                                    reset_cancel();
                                })
                            })
                            .child({
                                let submit = submit_form.clone();
                                mobile_inline_button("Save", Variant::Primary, move |_| {
                                    trigger_haptic(Haptic::Selection);
                                    submit();
                                })
                                .disabled(move || saving.get())
                            }),
                    )
            },
        ))
        .child(dynamic(move || {
            let (proj, glob) = grouped.get();
            let query_non_empty = !search_query.with(|q| q.trim().is_empty());
            if proj.is_empty() && glob.is_empty() {
                let msg = if query_non_empty {
                    "No matching snippets"
                } else {
                    "No snippets"
                };
                return view()
                    .w_full()
                    .py_5()
                    .items_center()
                    .child(mobile_footnote(msg))
                    .into_element();
            }

            let mut out = view().w_full().gap_2();
            for (heading, items) in [("PROJECT", proj), ("GLOBAL", glob)] {
                if items.is_empty() {
                    continue;
                }
                out = out.child(section_header(heading, None));
                let mut rows = view().w_full();
                for (idx, snippet) in items.into_iter().enumerate() {
                    let preview = crate::snippets::snippet_preview(&snippet.body, 110);
                    let tid_opt = thread_id.clone();
                    let snippet_primary = snippet.clone();
                    let snippet_insert = snippet.clone();
                    let snippet_pin = snippet.clone();
                    let id_del = snippet.id.clone();
                    let is_pinned = snippet.pinned;
                    let row = view()
                        .w_full()
                        .min_w(px(0.))
                        .py_1()
                        .when(idx > 0, |s| s.border_t_1().border_color(BORDER_SUBTLE))
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            press_target()
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(48.))
                                .py_1p5()
                                .pr_1()
                                .active(|s| s.opacity(0.72))
                                .on_press(move || {
                                    trigger_haptic(Haptic::Selection);
                                    if let Some(ref tid) = tid_opt {
                                        let outcome = chat_state::send_or_queue_text(
                                            ui,
                                            tid.clone(),
                                            snippet_primary.body.clone(),
                                        );
                                        if let chat_state::DirectSendOutcome::Blocked(reason) =
                                            outcome
                                        {
                                            let _ = ui.operation_error.try_set(reason);
                                        } else {
                                            crate::snippets::record_snippet_use(
                                                ui,
                                                snippet_primary.id.clone(),
                                            );
                                            state.close_sheet();
                                        }
                                    } else {
                                        editing_id.set(Some(snippet_primary.id.clone()));
                                        editing_rev.set(snippet_primary.revision);
                                        editing_project_id.set(snippet_primary.project_id.clone());
                                        new_title.set(snippet_primary.title.clone());
                                        new_body.set(snippet_primary.body.clone());
                                        new_scope.set(snippet_primary.scope);
                                        new_pinned.set(snippet_primary.pinned);
                                        form_error.set(String::new());
                                        creating.set(true);
                                    }
                                })
                                .child(
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .gap_0p5()
                                        .child(
                                            text(snippet.title.clone())
                                                .text_size(px(MOBILE_BODY))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(TEXT)
                                                .truncate(),
                                        )
                                        .child(mobile_footnote(preview).truncate()),
                                ),
                        )
                        .children(is_composer_mode.then(|| {
                            let tid_insert = thread_id.clone();
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label("Insert into draft")
                                .on_press(move || {
                                    trigger_haptic(Haptic::Selection);
                                    if let Some(ref tid) = tid_insert {
                                        crate::snippets::record_snippet_use(
                                            ui,
                                            snippet_insert.id.clone(),
                                        );
                                        let body = snippet_insert.body.clone();
                                        ui.chats.composer.drafts_by_thread.update(|m| {
                                            m.insert(tid.clone(), body.clone());
                                        });
                                        ui.chats.draft.set(body);
                                        state.close_sheet();
                                    }
                                })
                                .child(icon_tinted(Icon::Edit, MUTED).w(px(16.)).h(px(16.)))
                        }))
                        .child(
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(if is_pinned {
                                    "Unpin snippet"
                                } else {
                                    "Pin snippet"
                                })
                                .on_press(move || {
                                    trigger_haptic(Haptic::Selection);
                                    crate::snippets::toggle_pin_snippet(ui, &snippet_pin);
                                })
                                .child(
                                    icon_tinted(Icon::Pin, if is_pinned { ACCENT } else { MUTED })
                                        .w(px(16.))
                                        .h(px(16.)),
                                ),
                        )
                        .children((!is_composer_mode).then(|| {
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label("Delete snippet")
                                .on_press(move || {
                                    trigger_haptic(Haptic::Selection);
                                    crate::snippets::delete_snippet(ui, id_del.clone());
                                })
                                .child(icon_tinted(Icon::Close, DANGER).w(px(16.)).h(px(16.)))
                        }));
                    rows = rows.child(row);
                }
                out = out.child(rows);
            }
            out.into_element()
        }))
}
