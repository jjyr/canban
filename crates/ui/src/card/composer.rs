use super::*;
use canban_ui_kit::markdown::MarkdownInput;
use serde_json::json;

#[derive(Clone, PartialEq, Eq)]
struct BotPickerOption {
    bot_id: Option<String>,
    slug: String,
    profile_id: String,
}

static NEXT_CARD_REQ_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone, PartialEq, Eq)]
struct QueuedCardMessage {
    text: String,
    role: String,
}

impl QueuedCardMessage {
    fn preview(&self, max_chars: usize) -> String {
        let single_line = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut chars = single_line.chars();
        let taken: String = chars.by_ref().take(max_chars).collect();
        if chars.next().is_some() {
            format!("{taken}…")
        } else {
            taken
        }
    }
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
        ui.current_card()
            .and_then(|c| c.assignee)
            .unwrap_or_default()
    });
    let selected_role: Signal<String> = signal(initial_role);
    let note_mode: Signal<bool> = signal(false);
    let queued: Signal<Vec<QueuedCardMessage>> = signal(Vec::new());
    let cancelled_stream = stored(false);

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

    let shortcut_allowed = move || {
        matches!(ui.page.get().as_str(), "review" | "card")
            && ui.card_id() == ui.card.get()
            && ui.editing_comment.get().is_none()
            && !ui.files.sidebar_focused.get()
            && !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
    };

    let clear_composer = {
        let key = key.clone();
        move |expected_body: Option<&str>| {
            let mut value = draft
                .try_get()
                .unwrap_or_else(|| ui.drafts.with(|m| m.get(&key).cloned().unwrap_or_default()));
            if expected_body.is_none_or(|b| value.comment == b) {
                value.comment.clear();
                value.recipients.clear();
                value.suppressed_recipients.clear();
                value.uploads.retain(|a| !a.is_comment());
            }
            value.comment_error.clear();
            crate::drafts::put(ui, key.clone(), value.clone());
            draft.try_set(value);
        }
    };

    let dispatch_task_bot = {
        let card = card.clone();
        let key = key.clone();
        let clear_composer = clear_composer.clone();
        move |body: String,
              role: String,
              method: &'static str,
              clear_on_ok: bool,
              restore_on_err: Vec<QueuedCardMessage>| {
            let current_draft = draft.get_untracked();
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
            let card_id = card.clone();
            let key_done = key.clone();
            let thread_id = super::chat::resolve_card_thread_id(ui, &card_id);
            let req_num = NEXT_CARD_REQ_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let prefix = if method == "chat.steer" {
                "ui-card-steer"
            } else {
                "ui-card"
            };
            let client_request_key = format!("{prefix}:{card_id}:{}:{req_num}", ui.now_ms());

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
            let card_fallback = card_id.clone();
            let key_fallback = key_done.clone();
            let mentions_fallback = mentions.clone();
            let submitted_fallback = submitted_mentions.clone();
            let clear_ok = clear_composer.clone();

            dispatch_complete(ui, method, payload, move |result| match result {
                Ok(_) => {
                    if clear_on_ok {
                        clear_ok(Some(&body));
                    }
                    reading.latest();
                }
                Err(error) if method == "chat.send" && error.contains("Chat thread not found") => {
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
                                    if clear_on_ok
                                        && value.comment == body_fallback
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
                    if !restore_on_err.is_empty() {
                        queued.update(|list| {
                            let mut restored = restore_on_err;
                            restored.append(list);
                            *list = restored;
                        });
                    }
                    let mut value = draft.try_get().unwrap_or_else(|| {
                        ui.drafts
                            .with(|m| m.get(&key_done).cloned().unwrap_or_default())
                    });
                    value.comment_error = error;
                    crate::drafts::put(ui, key_done, value.clone());
                    draft.try_set(value);
                }
            });
        }
    };

    let steer_queue = {
        let dispatch_task_bot = dispatch_task_bot.clone();
        move || {
            if ui.current_card().is_none_or(|c| c.archived_at.is_some())
                || ui.is_method_pending("chat.steer")
                || super::attachments::busy(draft, true)
            {
                return;
            }
            let items = queued.get_untracked();
            if items.is_empty() {
                return;
            }
            let backup = items.clone();
            queued.set(Vec::new());
            let role = items
                .last()
                .map(|i| i.role.clone())
                .unwrap_or_else(|| selected_role.get_untracked());
            let combined = items
                .into_iter()
                .map(|i| i.text.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if !combined.is_empty() {
                cancelled_stream.replace(true);
                dispatch_task_bot(combined, role, "chat.steer", false, backup);
            }
        }
    };

    let steer_now = {
        let dispatch_task_bot = dispatch_task_bot.clone();
        let steer_queue = steer_queue.clone();
        move || {
            if ui.current_card().is_none_or(|c| c.archived_at.is_some())
                || ui.is_method_pending("chat.steer")
                || super::attachments::busy(draft, true)
            {
                return;
            }
            let body = comment.get_untracked();
            if !body.trim().is_empty() {
                let role = selected_role.get_untracked();
                cancelled_stream.replace(true);
                dispatch_task_bot(body, role, "chat.steer", true, Vec::new());
            } else {
                steer_queue();
            }
        }
    };

    let enqueue_current = {
        let clear_composer = clear_composer.clone();
        move || {
            let body = comment.get_untracked();
            let trimmed = body.trim().to_owned();
            if trimmed.is_empty() {
                return;
            }
            let role = selected_role.get_untracked();
            queued.update(|items| {
                items.push(QueuedCardMessage {
                    text: trimmed,
                    role,
                });
            });
            clear_composer(None);
        }
    };

    let edit_queued_head = {
        let key = key.clone();
        move || {
            let head = queued.with_untracked(|items| items.first().cloned());
            let Some(item) = head else {
                return;
            };
            queued.update(|items| {
                if !items.is_empty() {
                    items.remove(0);
                }
            });
            let mut value = draft
                .try_get()
                .unwrap_or_else(|| ui.drafts.with(|m| m.get(&key).cloned().unwrap_or_default()));
            value.comment = item.text;
            crate::drafts::put(ui, key.clone(), value.clone());
            draft.try_set(value);
            selected_role.set(item.role);
            note_mode.set(false);
            editor.focus();
        }
    };

    // Auto-drain FIFO queue when Task Bot finishes streaming naturally (not cancelled).
    let prev_streaming = stored(false);
    effect({
        let dispatch_task_bot = dispatch_task_bot.clone();
        move || {
            let now_streaming = streaming.get();
            let was_streaming = prev_streaming.replace(now_streaming);
            if was_streaming && !now_streaming {
                if cancelled_stream.replace(false) || ui.is_method_pending("chat.steer") {
                    return;
                }
                let next_item = queued.with_untracked(|items| items.first().cloned());
                if let Some(item) = next_item {
                    queued.update(|items| {
                        if !items.is_empty() {
                            items.remove(0);
                        }
                    });
                    dispatch_task_bot(
                        item.text.clone(),
                        item.role.clone(),
                        "chat.send",
                        false,
                        vec![item],
                    );
                }
            }
        }
    });

    editor.on_submit(shortcut_allowed, move || {
        ui.comment_submit.update(|n| *n += 1);
    });

    // Shift+Cmd+Enter -> immediate Steer via `chat.steer`.
    effect({
        let steer_now = steer_now.clone();
        move || {
            if !editor.active.get() || editor.held.get() || !shortcut_allowed() || note_mode.get() {
                return;
            }
            let steer = steer_now.clone();
            on_key_with(
                "mod+shift+enter",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    over_focused: nsh_core::keymap::OverFocused::Always,
                    ..Default::default()
                },
                move |_| {
                    if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                        api.hide_completions();
                    }
                    steer();
                },
            );
        }
    });

    // Up arrow on an empty composer pulls the queued head back into the editor.
    effect({
        let edit_queued_head = edit_queued_head.clone();
        move || {
            let has_queue = queued.with(|items| !items.is_empty());
            let draft_empty = comment.with(String::is_empty);
            if !editor.active.get()
                || editor.held.get()
                || !shortcut_allowed()
                || !draft_empty
                || !has_queue
            {
                return;
            }
            let edit_head = edit_queued_head.clone();
            on_key_with(
                "up",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    over_focused: nsh_core::keymap::OverFocused::Always,
                    ..Default::default()
                },
                move |_| {
                    edit_head();
                },
            );
        }
    });

    let composer_non_empty = computed(move || !comment.get().trim().is_empty());
    let enabled = computed(move || {
        !ui.is_method_pending("chat.send")
            && !ui.is_method_pending("chat.steer")
            && !ui.is_method_pending("comment.add")
            && composer_non_empty.get()
            && !super::attachments::busy(draft, true)
            && ui.current_card().is_some_and(|c| c.archived_at.is_none())
    });

    let seen = stored(ui.comment_submit.get_untracked());
    effect({
        let card = card.clone();
        let key = key.clone();
        let enqueue_current = enqueue_current.clone();
        let steer_queue = steer_queue.clone();
        let dispatch_task_bot = dispatch_task_bot.clone();
        move || {
            let ticket = ui.comment_submit.get();
            if seen.replace(ticket) == ticket
                || !ui.utility_popup.get_untracked().is_empty()
                || ui.quick_open.get_untracked()
                || ui.current_card().is_none_or(|c| c.archived_at.is_some())
            {
                return;
            }
            let is_note = note_mode.get_untracked();
            let is_streaming = streaming.get_untracked();
            let body = comment.get_untracked();
            let non_empty = !body.trim().is_empty();

            if is_note {
                if !enabled.get_untracked() {
                    return;
                }
                let body_note = body.clone();
                let key_note = key.clone();
                dispatch_complete(
                    ui,
                    "comment.add",
                    json!({
                        "card_id": card.clone(),
                        "body": body_note,
                        "mentions": [],
                    }),
                    move |res| {
                        let mut value = draft.try_get().unwrap_or_else(|| {
                            ui.drafts
                                .with(|m| m.get(&key_note).cloned().unwrap_or_default())
                        });
                        match res {
                            Ok(_) => {
                                if value.comment == body_note {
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
                        crate::drafts::put(ui, key_note, value.clone());
                        draft.try_set(value);
                    },
                );
                return;
            }

            if is_streaming {
                if non_empty {
                    if !super::attachments::busy(draft, true) {
                        enqueue_current();
                    }
                } else if queued.with_untracked(|items| !items.is_empty()) {
                    steer_queue();
                }
                return;
            }

            if !enabled.get_untracked() {
                return;
            }
            let role = selected_role.get_untracked();
            dispatch_task_bot(body, role, "chat.send", true, Vec::new());
        }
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
        editor.source(
            comment,
            "Message",
            "Message Task Bot, @bot, #Card, or #tag…",
        ),
        comment,
        computed(move || ui.current_card().map(|c| c.project_id).unwrap_or_default()),
        crate::references::ReferenceFormat::Markdown,
        Some(std::rc::Rc::new(move |id| {
            note_mode.set(false);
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
            let current = selected_role.get();
            let is_note = note_mode.get();
            let default_task_bot = !is_note && current.trim().is_empty();
            let mut bar = view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(
                    press_target()
                        .px_2()
                        .py_0p5()
                        .rounded(px(10.))
                        .bg(if default_task_bot { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .child(
                            text("Task Bot")
                                .text_size(px(11.5))
                                .font_weight(if default_task_bot {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if default_task_bot { ACCENT } else { MUTED }),
                        )
                        .on_press(move |_: &()| {
                            note_mode.set(false);
                            selected_role.set(String::new());
                            editor.focus();
                        }),
                )
                .child(
                    press_target()
                        .px_2()
                        .py_0p5()
                        .rounded(px(10.))
                        .bg(if is_note { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .child(
                            text("Note")
                                .text_size(px(11.5))
                                .font_weight(if is_note {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if is_note { ACCENT } else { MUTED }),
                        )
                        .on_press(move |_: &()| {
                            note_mode.set(true);
                            editor.focus();
                        }),
                );
            for opt in roles {
                let is_sel = !is_note
                    && (opt.slug == current || opt.bot_id.as_deref() == Some(current.as_str()));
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
                            if is_sel {
                                selected_role.set(String::new());
                            } else {
                                note_mode.set(false);
                                selected_role.set(r_click.clone());
                            }
                            editor.focus();
                        }),
                );
            }
            bar.into_element()
        }))
        .child(dynamic({
            let steer_queue = steer_queue.clone();
            let edit_queued_head = edit_queued_head.clone();
            move || {
                let items = queued.get();
                if items.is_empty() {
                    return view().into_element();
                }
                let count = items.len();
                let preview = items.first().map(|i| i.preview(72)).unwrap_or_default();
                let steer = steer_queue.clone();
                let edit_head = edit_queued_head.clone();
                view()
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .bg(INSET)
                    .border_l(px(2.))
                    .border_color(ACCENT)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w(px(0.))
                            .flex_1()
                            .child(
                                label(format!("Queued ({count}):"))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ACCENT)
                                    .flex_shrink_0(),
                            )
                            .child(
                                muted(format!("\"{preview}\""))
                                    .text_size(px(12.))
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                compact_action("Steer", Variant::Primary, move |_| {
                                    steer();
                                })
                                .disabled(move || {
                                    ui.current_card().is_none_or(|c| c.archived_at.is_some())
                                        || ui.is_method_pending("chat.steer")
                                        || super::attachments::busy(draft, true)
                                }),
                            )
                            .child(compact_action("Edit", Variant::Quiet, move |_| {
                                edit_head();
                            }))
                            .child(compact_action("×", Variant::Quiet, move |_| {
                                queued.update(|list| {
                                    if !list.is_empty() {
                                        list.remove(0);
                                    }
                                });
                            })),
                    )
                    .into_element()
            }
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
                .child(dynamic({
                    let cancel_card = cancel_card.clone();
                    let enqueue_current = enqueue_current.clone();
                    let steer_now = steer_now.clone();
                    move || {
                        let is_streaming = streaming.get();
                        let is_note = note_mode.get();
                        let non_empty = composer_non_empty.get();
                        let mut actions = view().flex_row().items_center().gap_1p5();
                        if is_streaming && !is_note {
                            if non_empty {
                                let enqueue = enqueue_current.clone();
                                let steer = steer_now.clone();
                                actions = actions
                                    .child(
                                        compact_action("Queue", Variant::Secondary, move |_| {
                                            enqueue();
                                        })
                                        .disabled(
                                            move || {
                                                ui.current_card()
                                                    .is_none_or(|c| c.archived_at.is_some())
                                                    || super::attachments::busy(draft, true)
                                            },
                                        ),
                                    )
                                    .child(
                                        compact_action("Steer", Variant::Primary, move |_| {
                                            steer();
                                        })
                                        .accessibility_label(|| Some("Steer · ⇧⌘⏎".into()))
                                        .disabled(move || ui.is_method_pending("chat.steer")),
                                    );
                            }
                            let cid = cancel_card.clone();
                            actions = actions.child(
                                compact_action("Stop", Variant::Danger, move |_| {
                                    cancelled_stream.replace(true);
                                    let tid = super::chat::resolve_card_thread_id(ui, &cid);
                                    dispatch(ui, "chat.cancel", json!({ "thread_id": tid }));
                                })
                                .disabled(move || ui.is_method_pending("chat.cancel")),
                            );
                        } else {
                            let label_text = if is_note { "Add Note" } else { "Send" };
                            actions = actions.child(
                                action(label_text, Variant::Primary, move |_| {
                                    ui.comment_submit.update(|n| *n += 1)
                                })
                                .accessibility_label(move || {
                                    Some(
                                        format!(
                                            "{label_text} · {}",
                                            crate::commands::shortcuts::SUBMIT_DISPLAY
                                        )
                                        .into(),
                                    )
                                })
                                .disabled(move || !enabled.get()),
                            );
                        }
                        actions.into_element()
                    }
                })),
        )
}
