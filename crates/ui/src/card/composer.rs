use super::*;
use canban_ui_kit::markdown::MarkdownInput;
use serde_json::json;

#[derive(Clone, PartialEq, Eq)]
struct BotPickerOption {
    bot_id: Option<String>,
    slug: String,
    profile_id: String,
}

pub fn render(ui: Ui, draft: Signal<Draft>, reading: Reading) -> impl IntoElement {
    let comment = proxy(draft, true);
    let editor = MarkdownInput::new();
    editor.restore_after(
        computed(move || ui.quick_open.get() || !ui.utility_popup.get().is_empty()),
        computed(move || {
            matches!(ui.page.get().as_str(), "review" | "card")
                && ui.card_id() == ui.card.get()
                && ui.editing_comment.get().is_none()
                && !ui.files.sidebar_focused.get()
        }),
    );
    reading.editor.replace(Some(editor));
    let card = untracked(|| ui.card_id());
    let key = format!("card:{card}");

    let initial_role = untracked(|| {
        let current_project = ui.current_card().map(|c| c.project_id).unwrap_or_default();
        ui.current_card()
            .and_then(|c| c.assignee)
            .or_else(|| {
                ui.snapshot.with(|snap| {
                    snap.bots
                        .iter()
                        .find(|b| {
                            b.enabled
                                && b.scope == canban_types::BotScope::Project
                                && b.scope_id.as_deref() == Some(current_project.as_str())
                        })
                        .map(|b| b.slug.clone())
                })
            })
            .unwrap_or_default()
    });
    let selected_role: Signal<String> = signal(initial_role);
    let send_seq = stored(0u64);

    let role_options = computed(move || {
        let current_project = ui.current_card().map(|c| c.project_id).unwrap_or_default();
        let mut bots: Vec<BotPickerOption> = ui.snapshot.with(|snap| {
            let mut project_bots: Vec<BotPickerOption> = snap
                .bots
                .iter()
                .filter(|b| {
                    b.enabled
                        && b.scope == canban_types::BotScope::Project
                        && b.scope_id.as_deref() == Some(current_project.as_str())
                })
                .map(|b| BotPickerOption {
                    bot_id: Some(b.id.clone()),
                    slug: b.slug.clone(),
                    profile_id: if b.acp_agent.trim().is_empty() {
                        b.profile_id.clone()
                    } else {
                        b.acp_agent.clone()
                    },
                })
                .collect();
            let mut custom_bots: Vec<BotPickerOption> = snap
                .bots
                .iter()
                .filter(|b| {
                    b.enabled
                        && !crate::chats::state::is_main_bot(b)
                        && b.scope == canban_types::BotScope::Specialist
                })
                .map(|b| BotPickerOption {
                    bot_id: Some(b.id.clone()),
                    slug: b.slug.clone(),
                    profile_id: if b.acp_agent.trim().is_empty() {
                        b.profile_id.clone()
                    } else {
                        b.acp_agent.clone()
                    },
                })
                .collect();
            custom_bots.sort_by(|a, b| a.slug.cmp(&b.slug));
            project_bots.extend(custom_bots);
            project_bots
        });
        bots.dedup_by(|a, b| a.slug == b.slug);
        bots
    });

    let streaming = computed({
        let cid = card.clone();
        move || super::chat::card_thread_streaming(ui, &cid)
    });

    editor.on_submit(
        move || {
            matches!(ui.page.get().as_str(), "review" | "card")
                && ui.card_id() == ui.card.get()
                && ui.editing_comment.get().is_none()
                && !ui.files.sidebar_focused.get()
                && !ui.quick_open.get()
                && ui.utility_popup.get().is_empty()
        },
        move || ui.comment_submit.update(|n| *n += 1),
    );

    let enabled = computed(move || {
        !ui.is_method_pending("chat.send")
            && !ui.is_method_pending("comment.add")
            && !comment.get().trim().is_empty()
            && !super::attachments::busy(draft, true)
            && ui.current_card().is_some_and(|c| c.archived_at.is_none())
    });

    let seen = stored(ui.comment_submit.get_untracked());
    effect(move || {
        let ticket = ui.comment_submit.get();
        if seen.replace(ticket) == ticket
            || !enabled.get_untracked()
            || !ui.utility_popup.get_untracked().is_empty()
            || ui.quick_open.get_untracked()
        {
            return;
        }
        let body = comment.get_untracked();
        let current_draft = draft.get_untracked();
        let role = selected_role.get_untracked();
        let selected_opt = role_options.with_untracked(|opts| {
            opts.iter()
                .find(|o| o.slug == role || o.bot_id.as_deref() == Some(role.as_str()))
                .cloned()
                .or_else(|| opts.iter().find(|o| o.profile_id == role).cloned())
        });
        let selected_bot_id = selected_opt.as_ref().and_then(|o| o.bot_id.clone());
        let profile_id = selected_opt
            .as_ref()
            .map(|o| o.profile_id.clone())
            .or_else(|| (!role.trim().is_empty()).then_some(role.clone()));
        let assignee = ui.current_card().and_then(|c| c.assignee);
        let mentions = crate::profiles::active_recipients_with_assignee(
            &[&body],
            &current_draft.recipients,
            profile_id.as_deref().or(assignee.as_deref()),
            &current_draft.suppressed_recipients,
            &ui.profiles.get_untracked(),
        );
        let submitted_mentions = mentions.clone();
        let card = card.clone();
        let key = key.clone();
        let thread_id = super::chat::resolve_card_thread_id(ui, &card);
        let req_num = send_seq.get().wrapping_add(1);
        send_seq.replace(req_num);
        let client_request_key = format!("ui-card:{card}:{req_num}");

        let mut payload = json!({
            "thread_id": thread_id,
            "text": body,
            "client_request_key": client_request_key,
        });
        if let Some(bot_id) = selected_bot_id {
            payload["bot_id"] = json!(bot_id);
        } else if let Some(ref pid) = profile_id {
            payload["profile_id"] = json!(pid);
        }

        let body_fallback = body.clone();
        let card_fallback = card.clone();
        let key_fallback = key.clone();
        let mentions_fallback = mentions.clone();
        let submitted_fallback = submitted_mentions.clone();

        dispatch_complete(ui, "chat.send", payload, move |result| match result {
            Ok(_) => {
                let mut value = draft.try_get().unwrap_or_else(|| {
                    ui.drafts.with(|m| m.get(&key).cloned().unwrap_or_default())
                });
                if value.comment == body {
                    value.comment.clear();
                    value.recipients.clear();
                    value.suppressed_recipients.clear();
                    value.uploads.retain(|a| !a.is_comment());
                }
                value.comment_error.clear();
                crate::drafts::put(ui, key, value.clone());
                draft.try_set(value);
                reading.latest();
            }
            Err(error) if error.contains("Chat thread not found") => {
                dispatch_complete(
                    ui,
                    "comment.add",
                    json!({
                        "card_id": card_fallback,
                        "body": body_fallback,
                        "mentions": mentions_fallback,
                    }),
                    move |fallback_res| {
                        let mut value = draft.try_get().unwrap_or_else(|| {
                            ui.drafts
                                .with(|m| m.get(&key_fallback).cloned().unwrap_or_default())
                        });
                        match fallback_res {
                            Ok(_) => {
                                if value.comment == body_fallback
                                    && value
                                        .recipients
                                        .iter()
                                        .all(|id| submitted_fallback.contains(id))
                                {
                                    value.comment.clear();
                                    value.recipients.clear();
                                    value.suppressed_recipients.clear();
                                    value.uploads.retain(|a| !a.is_comment());
                                }
                                value.comment_error.clear();
                                reading.latest();
                            }
                            Err(err) => value.comment_error = err,
                        }
                        crate::drafts::put(ui, key_fallback, value.clone());
                        draft.try_set(value);
                    },
                );
            }
            Err(error) => {
                let mut value = draft.try_get().unwrap_or_else(|| {
                    ui.drafts.with(|m| m.get(&key).cloned().unwrap_or_default())
                });
                value.comment_error = error;
                crate::drafts::put(ui, key, value.clone());
                draft.try_set(value);
            }
        });
    });

    editor.on_paste_files({
        let card = untracked(|| ui.card_id());
        move |files, uris| {
            super::attachments::add(
                ui,
                draft,
                card.clone(),
                files,
                super::attachments::paths(&uris),
                true,
            );
        }
    });

    let (source, reference_error) = crate::references::attach(
        ui,
        editor,
        editor.source(comment, "Message", "Message @bot, #Card, or #tag…"),
        comment,
        computed(move || ui.current_card().map(|c| c.project_id).unwrap_or_default()),
        crate::references::ReferenceFormat::Markdown,
        Some(std::rc::Rc::new(move |id| {
            selected_role.set(id.clone());
            draft.update(|d| {
                d.suppressed_recipients.retain(|p| p != &id);
                if !d.recipients.contains(&id) {
                    d.recipients.push(id);
                }
            });
        })),
    );

    let cancel_card = untracked(|| ui.card_id());
    view()
        .element_ref(&reading.composer)
        .on_touch(move |e: &TouchEvent| {
            if e.phase == TouchPhase::Start && ui.files.sidebar_focused.get_untracked() {
                ui.files.sidebar_focused.set(false);
            }
        })
        .on_file_drop({
            let card = untracked(|| ui.card_id());
            move |e: &nsh_core::element::FileDropEvent| {
                super::attachments::add(
                    ui,
                    draft,
                    card.clone(),
                    Vec::new(),
                    super::attachments::paths(&e.uris),
                    true,
                );
            }
        })
        .border_t_1()
        .border_color(BORDER)
        .p_2()
        .gap_1p5()
        .flex_shrink_0()
        .child(dynamic(move || {
            let roles = role_options.get();
            if roles.is_empty() {
                return view().into_element();
            }
            let current = selected_role.get();
            let mut bar = view().flex_row().flex_wrap().items_center().gap_1();
            for opt in roles {
                let is_sel = opt.slug == current || opt.bot_id.as_deref() == Some(current.as_str());
                let r_click = opt.slug.clone();
                bar = bar.child(
                    press_target()
                        .px_2()
                        .py_0p5()
                        .rounded(px(10.))
                        .bg(if is_sel { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .child(
                            text(format!("@{}", opt.slug))
                                .text_size(px(11.5))
                                .font_weight(if is_sel {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if is_sel { ACCENT } else { MUTED }),
                        )
                        .on_press(move |_: &()| {
                            selected_role.set(r_click.clone());
                            editor.focus();
                        }),
                );
            }
            bar.into_element()
        }))
        .child(editor.render_write_only(comment, source, true, reading.composer_height))
        .child(when(
            move || !reference_error.get().is_empty(),
            move || notice(move || reference_error.get(), Tone::Attention),
        ))
        .child(when(
            move || draft.with(|d| !d.comment_error.is_empty()),
            move || notice(move || draft.get().comment_error, Tone::Danger),
        ))
        .child(
            view()
                .flex_row()
                .items_end()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .child(super::attachments::controls(
                            ui,
                            draft,
                            editor,
                            true,
                            untracked(|| ui.card_id()),
                        )),
                )
                .child(when(
                    move || streaming.get(),
                    move || {
                        let cid = cancel_card.clone();
                        action("Cancel", Variant::Quiet, move |_| {
                            let tid = super::chat::resolve_card_thread_id(ui, &cid);
                            dispatch(ui, "chat.cancel", json!({ "thread_id": tid }));
                        })
                        .disabled(move || ui.is_method_pending("chat.cancel"))
                    },
                ))
                .child(
                    action("Send", Variant::Primary, move |_| {
                        ui.comment_submit.update(|n| *n += 1)
                    })
                    .accessibility_label(|| {
                        Some(
                            format!("Send · {}", crate::commands::shortcuts::SUBMIT_DISPLAY).into(),
                        )
                    })
                    .disabled(move || !enabled.get()),
                ),
        )
}
