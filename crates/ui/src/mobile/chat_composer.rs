//! Mobile chat composer dock: queued follow-up / steer bar, attached image chips & picker,
//! slash/task/agent completion sheet, and multi-line composer bar with quick model switch pill.

use super::{
    MobileSheet, MobileState, MobileTab,
    chat_config::open_quick_model_picker,
    chats::{ChatThreadViewModel, status_pill},
    chrome::{
        MOBILE_BODY, composer_bottom_pad, effective_keyboard_height, is_web_offline,
        mobile_footnote, mobile_inline_button, trigger_haptic,
    },
};
use crate::chats::{commands as chat_commands, state as chat_state, turn_engine};
use crate::components::composer::{
    ComposerTrigger, ComposerTriggerKind, apply_composer_completion, collect_agent_candidates,
    collect_task_candidates, detect_composer_trigger,
};
use crate::presenter::*;
use canban_types::{BotCommandInfo, MAIN_BOT_ID};
use canban_ui_kit::{tokens::*, *};
use nsh_core::{Haptic, prelude::*};
use std::rc::Rc;

const MAX_MOBILE_ATTACHED_IMAGES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileImageAttachment {
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn pick_mobile_images(ui: Ui, attached_images: Signal<Vec<MobileImageAttachment>>) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
    ui.spawn(async move {
        let result = file_dialog()
            .title("Attach images")
            .button_label("Attach")
            .open_files()
            .await;
        match result {
            Ok(paths) if !paths.is_empty() => {
                let mut added = Vec::new();
                for path in paths {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "image.png".to_owned());
                    let Ok(data) = std::fs::read(&path) else {
                        continue;
                    };
                    if data.len() > MAX_IMAGE_BYTES {
                        let _ = ui
                            .operation_error
                            .try_set(format!("{name} exceeds 8 MiB image limit"));
                        continue;
                    }
                    let mime = nsh_core::platform::clipboard::Image::sniff(&data)
                        .map(|img| img.mime.to_owned())
                        .or_else(|| {
                            let ext = path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(str::to_ascii_lowercase)?;
                            match ext.as_str() {
                                "png" => Some("image/png".to_owned()),
                                "jpg" | "jpeg" => Some("image/jpeg".to_owned()),
                                "gif" => Some("image/gif".to_owned()),
                                "webp" => Some("image/webp".to_owned()),
                                _ => None,
                            }
                        });
                    let Some(mime_type) = mime else {
                        continue;
                    };
                    added.push(MobileImageAttachment {
                        name,
                        mime_type,
                        data_base64: STANDARD.encode(&data),
                    });
                }
                if !added.is_empty()
                    && let Some(mut list) = attached_images.try_get()
                {
                    let remaining = MAX_MOBILE_ATTACHED_IMAGES.saturating_sub(list.len());
                    if added.len() > remaining {
                        ui.notify("Up to 8 images per message");
                    }
                    list.extend(added.into_iter().take(remaining));
                    let _ = attached_images.try_set(list);
                }
            }
            Ok(_) => {}
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(super) fn pick_mobile_images(ui: Ui, attached_images: Signal<Vec<MobileImageAttachment>>) {
    ui.spawn(async move {
        let picked = crate::backend_web::pick_web_images().await;
        if picked.is_empty() {
            return;
        }
        let added: Vec<MobileImageAttachment> = picked
            .into_iter()
            .filter(|img| !img.data_base64.trim().is_empty())
            .map(|img| MobileImageAttachment {
                name: if img.name.trim().is_empty() {
                    "image.png".to_owned()
                } else {
                    img.name
                },
                mime_type: if img.media_type.trim().is_empty() {
                    "image/png".to_owned()
                } else {
                    img.media_type
                },
                data_base64: img.data_base64,
            })
            .collect();
        if !added.is_empty()
            && let Some(mut list) = attached_images.try_get()
        {
            let remaining = MAX_MOBILE_ATTACHED_IMAGES.saturating_sub(list.len());
            if added.len() > remaining {
                ui.notify("Up to 8 images per message");
            }
            list.extend(added.into_iter().take(remaining));
            let _ = attached_images.try_set(list);
        }
    });
}

fn to_chat_images(
    ui: Ui,
    imgs: Vec<MobileImageAttachment>,
) -> Vec<chat_state::ChatImageAttachment> {
    let now_ms = ui.now_ms();
    imgs.into_iter()
        .map(|img| chat_state::ChatImageAttachment {
            id: ui.chats.next_request_key("mob-img", now_ms),
            name: img.name,
            mime_type: img.mime_type,
            data_base64: img.data_base64,
        })
        .collect()
}

pub(super) fn from_chat_images(
    imgs: Vec<chat_state::ChatImageAttachment>,
) -> Vec<MobileImageAttachment> {
    imgs.into_iter()
        .map(|img| MobileImageAttachment {
            name: img.name,
            mime_type: img.mime_type,
            data_base64: img.data_base64,
        })
        .collect()
}

/// Dispatcher callback invoked by [`MobileComposerDock`] to submit or steer a chat turn.
pub(super) type MobileChatDispatcher = Rc<
    dyn Fn(
        &'static str,
        String,
        Vec<MobileImageAttachment>,
        bool,
        Vec<chat_state::QueuedChatMessage>,
    ),
>;

/// Stateful mobile chat composer dock owning composer focus/input ref, placeholder
/// projection, send/queue/steer dispatch, and the four stacked composer surfaces
/// (queued follow-up bar, attachment strip, slash/task/agent picker, and input bar).
pub(super) struct MobileComposerDock {
    pub(super) ui: Ui,
    pub(super) state: MobileState,
    pub(super) thread_id: String,
    pub(super) model: Memo<ChatThreadViewModel>,
    pub(super) draft: Signal<String>,
    pub(super) attached_images: Signal<Vec<MobileImageAttachment>>,
    pub(super) is_streaming: Memo<bool>,
    pub(super) bot_commands: Signal<Vec<BotCommandInfo>>,
    pub(super) quick_model_picker_open: Signal<bool>,
    pub(super) needs_you_expanded: Signal<bool>,
    pub(super) dispatch: MobileChatDispatcher,
}

impl MobileComposerDock {
    fn build_placeholder(&self) -> Memo<String> {
        let is_streaming = self.is_streaming;
        let model = self.model;
        computed(move || {
            let streaming = is_streaming.get();
            let web_offline = is_web_offline();
            model.with(|m| {
                if !m.bot_enabled {
                    "Bot disabled".to_owned()
                } else if let Some(ref ext) = m.external_channel {
                    let handle = ext
                        .account_handle
                        .as_deref()
                        .map(|h| h.trim().trim_start_matches('@'))
                        .filter(|s| !s.is_empty())
                        .unwrap_or("bot");
                    let chat = ext
                        .chat_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&m.title);
                    format!("Reply as @{handle} to {chat}…")
                } else if m.host_offline || web_offline {
                    "Message (queues offline)…".to_owned()
                } else if streaming {
                    "Queue follow-up…".to_owned()
                } else {
                    "Message, #Task, @agent, /command…".to_owned()
                }
            })
        })
    }

    fn make_send_or_queue(&self) -> Rc<dyn Fn()> {
        let ui = self.ui;
        let model = self.model;
        let draft = self.draft;
        let attached_images = self.attached_images;
        let is_streaming = self.is_streaming;
        let dispatch_send = self.dispatch.clone();
        let tid_queue = self.thread_id.clone();
        Rc::new(move || {
            if !model.with_untracked(|m| m.bot_enabled) {
                return;
            }
            let text_val = draft.get_untracked().trim().to_owned();
            let imgs = attached_images.get_untracked();
            if text_val.is_empty() && imgs.is_empty() {
                return;
            }
            if is_streaming.get_untracked() {
                trigger_haptic(Haptic::Selection);
                let chat_imgs = to_chat_images(ui, imgs);
                turn_engine::enqueue_queued_message(
                    ui,
                    &tid_queue,
                    text_val,
                    chat_imgs,
                    ui.now_ms(),
                );
                draft.set(String::new());
                attached_images.set(Vec::new());
                ui.chats.composer.drafts_by_thread.update(|m| {
                    m.remove(&tid_queue);
                });
                turn_engine::clear_pending_send_key(ui, &tid_queue);
            } else {
                dispatch_send("chat.send", text_val, imgs, true, Vec::new());
            }
        })
    }

    fn make_steer_now(&self) -> Rc<dyn Fn()> {
        let ui = self.ui;
        let draft = self.draft;
        let attached_images = self.attached_images;
        let dispatch_steer = self.dispatch.clone();
        let tid_steer = self.thread_id.clone();
        Rc::new(move || {
            let text_val = draft.get_untracked().trim().to_owned();
            let imgs = attached_images.get_untracked();
            if !text_val.is_empty() || !imgs.is_empty() {
                dispatch_steer("chat.steer", text_val, imgs, true, Vec::new());
                return;
            }
            let Some((combined_text, combined_chat_images, restore_items)) =
                turn_engine::take_all_queued_for_steer(ui, &tid_steer)
            else {
                return;
            };
            let combined_images = from_chat_images(combined_chat_images);
            dispatch_steer(
                "chat.steer",
                combined_text,
                combined_images,
                false,
                restore_items,
            );
        })
    }

    /// Renders the four stacked composer dock elements in exact parent-column order without
    /// adding extra wrapper nodes to the thread layout tree.
    pub(super) fn render(self) -> [AnyElement; 4] {
        let composer_focused = signal(false);
        let composer_input_ref = element_ref();
        let needs_you_expanded = self.needs_you_expanded;
        effect(move || {
            if composer_focused.get() {
                needs_you_expanded.set(false);
            }
        });
        let composer_placeholder = self.build_placeholder();
        let send_or_queue = self.make_send_or_queue();
        let steer_now = self.make_steer_now();
        [
            self.render_queue_bar(steer_now.clone(), composer_input_ref),
            self.render_attachment_strip(),
            self.render_trigger_picker(composer_focused),
            self.render_composer_bar(
                send_or_queue,
                steer_now,
                composer_focused,
                composer_input_ref,
                composer_placeholder,
            ),
        ]
    }

    fn render_queue_bar(
        &self,
        steer_now: Rc<dyn Fn()>,
        composer_input_ref: ElementRef,
    ) -> AnyElement {
        let ui = self.ui;
        let thread_id = self.thread_id.clone();
        let model = self.model;
        let draft = self.draft;
        let attached_images = self.attached_images;
        (dynamic({
            let steer_bar = steer_now.clone();
            let tid_q = thread_id.clone();
            move || {
                let items = turn_engine::queued_messages_for_thread(ui, &tid_q);
                let queued_wf = ui
                    .snapshot
                    .with(|snap| crate::workflow_trigger::queued_workflow_for_thread(snap, &tid_q));
                if items.is_empty() && queued_wf.is_none() {
                    return view().into_element();
                }
                let mut stack = view().w_full().min_w(px(0.)).overflow_hidden();
                if let Some(qw) = queued_wf {
                    let wf_label = crate::workflow_trigger::queued_workflow_label(&qw);
                    let tid_cancel = qw.thread_id.clone();
                    stack = stack.child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .pl_3()
                            .pr_1()
                            .border_t_1()
                            .border_color(BORDER_SUBTLE)
                            .bg(INSET)
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .py_2()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        icon_tinted(Icon::Trigger, ACCENT)
                                            .w(px(14.))
                                            .h(px(14.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text(format!("Next · Workflow: {wf_label}"))
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.)),
                                    ),
                            )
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
                                    .accessibility_label(Some(SharedString::from(
                                        "Cancel queued workflow",
                                    )))
                                    .disabled(move || ui.is_method_pending("workflow.queue.cancel"))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        crate::workflow_trigger::cancel_queued_workflow(
                                            ui,
                                            tid_cancel.clone(),
                                        );
                                    })
                                    .child(icon_tinted(Icon::Close, MUTED).w(px(15.)).h(px(15.))),
                            ),
                    );
                }
                if items.is_empty() {
                    return stack.into_element();
                }
                let count = items.len();
                let first_item = items.first().cloned();
                let preview = first_item
                    .as_ref()
                    .map(|q| {
                        if !q.text.trim().is_empty() {
                            crate::chats::parts::normalize_inline_text(&q.text)
                        } else {
                            format!("{} image(s)", q.images.len())
                        }
                    })
                    .unwrap_or_default();
                let first_id = first_item
                    .as_ref()
                    .map(|q| q.id.clone())
                    .unwrap_or_default();
                let tid_rm = tid_q.clone();
                let tid_edit = tid_q.clone();
                let tid_steer_dis = tid_q.clone();
                let first_id_edit = first_id.clone();
                let steer_btn = steer_bar.clone();
                let steer_disabled = move || {
                    ui.is_entity_pending(&tid_steer_dis)
                        || turn_engine::is_thread_stopping_reactive(ui, &tid_steer_dis)
                        || model.with(|m| !m.bot_enabled || m.host_offline)
                        || is_web_offline()
                };
                let mut prefix_row = view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .child(status_pill("Queued", Tone::Info));
                if count > 1 {
                    prefix_row = prefix_row.child(
                        text(format!("+{}", count - 1))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED)
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }
                stack
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .px_3()
                            .py_1p5()
                            .border_t_1()
                            .border_color(BORDER)
                            .bg(INSET)
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1p5()
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(prefix_row)
                                    .child(
                                        text(preview)
                                            .text_size(px(13.))
                                            .line_height(px(18.))
                                            .text_color(TEXT)
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate(),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_shrink_0()
                                    .flex_row()
                                    .items_center()
                                    .gap_0p5()
                                    .child(
                                        press_target()
                                            .app_class(motion::CONTROL_TRANSITION)
                                            .w(px(44.))
                                            .h(px(44.))
                                            .min_w(px(44.))
                                            .min_h(px(44.))
                                            .rounded(px(RADIUS))
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.82).scale(0.96))
                                            .accessibility_label(Some(SharedString::from(
                                                "Edit queued message",
                                            )))
                                            .child(
                                                icon_tinted(Icon::Edit, MUTED)
                                                    .w(px(16.))
                                                    .h(px(16.)),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                let popped = turn_engine::pop_queued_message_by_id(
                                                    ui,
                                                    &tid_edit,
                                                    &first_id_edit,
                                                );
                                                if let Some(item) = popped {
                                                    let cur = draft.get_untracked();
                                                    let next_text = if cur.trim().is_empty() {
                                                        item.text
                                                    } else if item.text.trim().is_empty() {
                                                        cur
                                                    } else {
                                                        format!("{}\n{}", item.text, cur)
                                                    };
                                                    draft.set(next_text.clone());
                                                    ui.chats.composer.drafts_by_thread.update(
                                                        |m| {
                                                            if next_text.is_empty() {
                                                                m.remove(&tid_edit);
                                                            } else {
                                                                m.insert(
                                                                    tid_edit.clone(),
                                                                    next_text,
                                                                );
                                                            }
                                                        },
                                                    );
                                                    if !item.images.is_empty() {
                                                        let restored =
                                                            from_chat_images(item.images);
                                                        attached_images.update(|imgs| {
                                                            imgs.extend(restored);
                                                        });
                                                    }
                                                    composer_input_ref.focus();
                                                }
                                            }),
                                    )
                                    .child(
                                        press_target()
                                            .app_class(motion::CONTROL_TRANSITION)
                                            .w(px(44.))
                                            .h(px(44.))
                                            .min_w(px(44.))
                                            .min_h(px(44.))
                                            .rounded(px(RADIUS))
                                            .bg(SELECTED)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.82).scale(0.96))
                                            .disabled(steer_disabled)
                                            .disabled_style(|s| s.opacity(0.4))
                                            .accessibility_label(Some(SharedString::from(
                                                "Steer now",
                                            )))
                                            .child(
                                                icon_tinted(Icon::Zap, ACCENT)
                                                    .w(px(16.))
                                                    .h(px(16.)),
                                            )
                                            .on_press(move |_: &()| {
                                                steer_btn();
                                            }),
                                    )
                                    .child(
                                        press_target()
                                            .app_class(motion::CONTROL_TRANSITION)
                                            .w(px(44.))
                                            .h(px(44.))
                                            .min_w(px(44.))
                                            .min_h(px(44.))
                                            .rounded(px(RADIUS))
                                            .bg(CLEAR)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.82).scale(0.96))
                                            .accessibility_label(Some(SharedString::from(
                                                "Remove queued message",
                                            )))
                                            .child(
                                                icon_tinted(Icon::Close, MUTED)
                                                    .w(px(16.))
                                                    .h(px(16.)),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                turn_engine::remove_queued_message_by_id(
                                                    ui, &tid_rm, &first_id,
                                                );
                                            }),
                                    ),
                            ),
                    )
                    .into_element()
            }
        }))
        .into_element()
    }

    fn render_attachment_strip(&self) -> AnyElement {
        let state = self.state;
        let attached_images = self.attached_images;
        (dynamic(move || {
            let imgs = attached_images.get();
            if imgs.is_empty() {
                return view().into_element();
            }
            let mut row = view()
                .w_full()
                .px_3()
                .py_1p5()
                .border_t_1()
                .border_color(BORDER)
                .bg(BACKGROUND)
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5();
            for (idx, img) in imgs.into_iter().enumerate() {
                let chip_name = if img.name.trim().is_empty() {
                    "image".to_owned()
                } else {
                    img.name.clone()
                };
                let preview = crate::image_preview::ImagePreview {
                    name: chip_name.clone(),
                    mime_type: img.mime_type,
                    data_base64: img.data_base64,
                    width: None,
                    height: None,
                };
                row = row.child(
                    view()
                        .max_w_full()
                        .min_h(px(44.))
                        .rounded_full()
                        .bg(SURFACE)
                        .flex_row()
                        .items_center()
                        .child(
                            press_target()
                                .min_w(px(0.))
                                .flex_shrink(1.)
                                .min_h(px(44.))
                                .pl_3()
                                .pr_1()
                                .rounded_full()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(Some(SharedString::from(format!(
                                    "Preview {chip_name}"
                                ))))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    state.open_sheet(MobileSheet::ImagePreview(preview.clone()));
                                })
                                .child(icon_tinted(Icon::Paperclip, ACCENT).w(px(13.)).h(px(13.)))
                                .child(
                                    text(chip_name)
                                        .text_size(px(12.5))
                                        .text_color(TEXT)
                                        .truncate(),
                                ),
                        )
                        .child(
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(Some(SharedString::from("Remove image")))
                                .child(icon_tinted(Icon::Close, MUTED).w(px(13.)).h(px(13.)))
                                .on_press(move |_: &()| {
                                    attached_images.update(|list| {
                                        if idx < list.len() {
                                            list.remove(idx);
                                        }
                                    });
                                }),
                        ),
                );
            }
            row.into_element()
        }))
        .into_element()
    }

    fn render_trigger_picker(&self, composer_focused: Signal<bool>) -> AnyElement {
        let ui = self.ui;
        let thread_id = self.thread_id.clone();
        let model = self.model;
        let draft = self.draft;
        let bot_commands = self.bot_commands;
        ({
            let composer_trigger: Memo<Option<ComposerTrigger>> = computed(move || {
                let text_val = draft.get();
                detect_composer_trigger(&text_val)
            });
            let composer_picker_enabled = computed(move || {
                let m = model.get();
                m.bot_enabled && m.has_acp_runtime
            });
            let tid_picker = thread_id.clone();
            dynamic(move || {
                let Some(trigger) = composer_trigger.get() else {
                    return view().into_element();
                };
                if !composer_picker_enabled.get() {
                    return view().into_element();
                }
                let mut list = view().w_full().gap_0();
                let mut count = 0usize;
                match trigger.kind {
                    ComposerTriggerKind::Slash => {
                        let matches: Vec<BotCommandInfo> = bot_commands.with(|cmds| {
                            chat_commands::filter_commands(
                                cmds,
                                &trigger.query,
                                chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                            )
                            .into_iter()
                            .cloned()
                            .collect()
                        });
                        for (idx, cmd) in matches.into_iter().enumerate() {
                            count += 1;
                            let cmd_name = cmd.name.clone();
                            let tid_cmd = tid_picker.clone();
                            let is_project_skill = chat_commands::is_project_skill(&cmd);
                            let is_skill = cmd.kind.as_deref() == Some("skill");
                            let hint = cmd
                                .input_hint
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned);
                            let mut row = press_target()
                                .w_full()
                                .min_h(px(44.))
                                .px_3()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let cur = draft.get_untracked();
                                    if let Some(active_trigger) =
                                        chat_commands::detect_slash_trigger(&cur, None)
                                    {
                                        let updated = chat_commands::apply_slash_completion(
                                            &cur,
                                            &active_trigger,
                                            &cmd_name,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.composer.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_cmd);
                                            } else {
                                                m.insert(tid_cmd.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row.child(
                                text(format!("/{}", cmd.name))
                                    .font_family(MONO_FONT)
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(TEXT)
                                    .flex_shrink_0(),
                            );
                            if let Some(h) = hint {
                                row = row.child(
                                    text(h)
                                        .font_family(MONO_FONT)
                                        .text_size(px(12.))
                                        .text_color(MUTED)
                                        .flex_shrink_0(),
                                );
                            }
                            if is_skill {
                                row = row.child(
                                    view()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(RADIUS_SM))
                                        .bg(INSET)
                                        .flex_shrink_0()
                                        .child(
                                            text(if is_project_skill {
                                                "project skill"
                                            } else {
                                                "skill"
                                            })
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(MUTED),
                                        ),
                                );
                            }
                            if !cmd.description.trim().is_empty() {
                                row = row.child(
                                    text(cmd.description)
                                        .text_size(px(12.5))
                                        .text_color(MUTED)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            }
                            list = list.child(row);
                        }
                    }
                    ComposerTriggerKind::Task => {
                        let (scope_id, host_id) =
                            model.with_untracked(|m| (m.scope_id.clone(), m.host_id.clone()));
                        let matches = collect_task_candidates(
                            ui,
                            scope_id.as_deref(),
                            &host_id,
                            &trigger.query,
                            chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                        );
                        for (idx, card) in matches.into_iter().enumerate() {
                            count += 1;
                            let num_str = card.number.to_string();
                            let tid_task = tid_picker.clone();
                            let mut row = press_target()
                                .w_full()
                                .min_h(px(44.))
                                .px_3()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let cur = draft.get_untracked();
                                    if let Some(active_trigger) = detect_composer_trigger(&cur)
                                        && active_trigger.kind == ComposerTriggerKind::Task
                                    {
                                        let updated = apply_composer_completion(
                                            &cur,
                                            &active_trigger,
                                            '#',
                                            &num_str,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.composer.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_task);
                                            } else {
                                                m.insert(tid_task.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row
                                .child(
                                    text(format!("#{}", card.number))
                                        .font_family(MONO_FONT)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ACCENT)
                                        .tabular_nums()
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(card.title)
                                        .text_size(px(13.))
                                        .text_color(TEXT)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            if !card.stage.trim().is_empty() {
                                row = row.child(mobile_footnote(card.stage).flex_shrink_0());
                            }
                            list = list.child(row);
                        }
                    }
                    ComposerTriggerKind::Agent => {
                        let host_id = model.with_untracked(|m| m.host_id.clone());
                        let matches = collect_agent_candidates(
                            ui,
                            &host_id,
                            &trigger.query,
                            chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                        );
                        for (idx, agent) in matches.into_iter().enumerate() {
                            count += 1;
                            let handle_insert = agent.handle.clone();
                            let tid_agent = tid_picker.clone();
                            let mut row = press_target()
                                .w_full()
                                .min_h(px(44.))
                                .px_3()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let cur = draft.get_untracked();
                                    if let Some(active_trigger) = detect_composer_trigger(&cur)
                                        && active_trigger.kind == ComposerTriggerKind::Agent
                                    {
                                        let updated = apply_composer_completion(
                                            &cur,
                                            &active_trigger,
                                            '@',
                                            &handle_insert,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.composer.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_agent);
                                            } else {
                                                m.insert(tid_agent.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row
                                .child(
                                    text(format!("@{}", agent.handle))
                                        .font_family(MONO_FONT)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    view()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(RADIUS_SM))
                                        .bg(INSET)
                                        .flex_shrink_0()
                                        .child(
                                            text(agent.tag)
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(MUTED),
                                        ),
                                );
                            if !agent.label.eq_ignore_ascii_case(&agent.handle) {
                                row = row.child(
                                    text(agent.label)
                                        .text_size(px(12.5))
                                        .text_color(MUTED)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            }
                            list = list.child(row);
                        }
                    }
                }
                if count == 0 {
                    return view().into_element();
                }
                view()
                    .w_full()
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(SURFACE)
                    .child(
                        scroll()
                            .w_full()
                            .max_h(move || {
                                px(
                                    if effective_keyboard_height() > 0.0 || composer_focused.get() {
                                        160.
                                    } else {
                                        220.
                                    },
                                )
                            })
                            .child(list),
                    )
                    .into_element()
            })
        })
        .into_element()
    }

    fn render_composer_bar(
        &self,
        send_or_queue: Rc<dyn Fn()>,
        steer_now: Rc<dyn Fn()>,
        composer_focused: Signal<bool>,
        composer_input_ref: ElementRef,
        composer_placeholder: Memo<String>,
    ) -> AnyElement {
        let ui = self.ui;
        let state = self.state;
        let thread_id = self.thread_id.clone();
        let model = self.model;
        let draft = self.draft;
        let attached_images = self.attached_images;
        let is_streaming = self.is_streaming;
        let quick_model_picker_open = self.quick_model_picker_open;
        ({
            let send_submit = send_or_queue.clone();
            let steer_submit = steer_now.clone();
            let tid_for_stop = thread_id.clone();
            let composer_mode = computed(move || {
                let m = model.get();
                (m.bot_enabled, m.has_acp_runtime, m.supports_image, m.bot_id)
            });
            dynamic(move || {
                let (bot_enabled, has_acp, supports_image, bot_id) = composer_mode.get();
                let bottom_pad = move || px(composer_bottom_pad());

                if !bot_enabled {
                    let bid = bot_id.unwrap_or_else(|| MAIN_BOT_ID.to_owned());
                    let bid_dis = bid.clone();
                    return view()
                        .w_full()
                        .px_4()
                        .pt_2p5()
                        .pb(bottom_pad)
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(status_pill("Disabled", Tone::Neutral))
                        .child(
                            mobile_inline_button("Enable", Variant::Primary, move |_| {
                                trigger_haptic(Haptic::Selection);
                                chat_state::enable_bot(ui, bid.clone());
                            })
                            .disabled(move || ui.is_entity_pending(&bid_dis)),
                        )
                        .into_element();
                }

                if !has_acp {
                    return view()
                        .w_full()
                        .px_4()
                        .pt_2p5()
                        .pb(bottom_pad)
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(mobile_footnote("No Agent Runtime detected"))
                        .child(mobile_inline_button(
                            "Agent Runtimes",
                            Variant::Primary,
                            move |_| {
                                trigger_haptic(Haptic::Selection);
                                state.select_tab(MobileTab::Settings);
                            },
                        ))
                        .into_element();
                }

                let send_btn = send_submit.clone();
                let send_mod_enter = send_submit.clone();
                effect(move || {
                    if !composer_focused.get() {
                        return;
                    }
                    let send = send_mod_enter.clone();
                    on_key_with(
                        "mod+enter",
                        KeyOptions {
                            when: nsh_core::keymap::When::Always,
                            over_focused: nsh_core::keymap::OverFocused::Always,
                            ..Default::default()
                        },
                        move |_| send(),
                    );
                });
                let tid_cancel = tid_for_stop.clone();
                let tid_draft = tid_for_stop.clone();
                let attach_btn = supports_image.then(|| {
                    press_target()
                        .app_class(motion::CONTROL_TRANSITION)
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .rounded_full()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .active(|s| s.opacity(0.82).scale(0.96))
                        .accessibility_label(Some(SharedString::from("Attach images")))
                        .child(icon_tinted(Icon::Paperclip, MUTED).w(px(18.)).h(px(18.)))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            pick_mobile_images(ui, attached_images);
                        })
                });
                let steer_btn = steer_submit.clone();
                let trailing_action = dynamic(move || {
                    let send_cb = send_btn.clone();
                    let tid_stop = tid_cancel.clone();
                    let (stopping, queued_stop) =
                        turn_engine::thread_stop_flags_reactive(ui, &tid_stop);
                    let compact_stop = |disabled: bool, on_stop: Rc<dyn Fn()>| {
                        press_target()
                            .app_class(motion::CONTROL_TRANSITION)
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .disabled(move || disabled)
                            .disabled_style(|s| s.opacity(0.4))
                            .accessibility_label(Some(SharedString::from(if disabled {
                                "Stopping"
                            } else {
                                "Stop"
                            })))
                            .child(
                                view()
                                    .w(px(36.))
                                    .h(px(36.))
                                    .rounded_full()
                                    .bg(DANGER_FILL)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(
                                        icon_tinted(Icon::Stop, ON_ACCENT).w(px(14.)).h(px(14.)),
                                    ),
                            )
                            .on_press(move |_: &()| on_stop())
                    };
                    let make_queue_btn = move |send_q: Rc<dyn Fn()>| {
                        press_target()
                            .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .accessibility_label(Some(SharedString::from("Queue")))
                            .child(
                                view()
                                    .w(px(36.))
                                    .h(px(36.))
                                    .rounded_full()
                                    .bg(INSET)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(icon_tinted(Icon::ArrowUp, TEXT).w(px(16.)).h(px(16.))),
                            )
                            .on_press(move |_: &()| {
                                let keep_focus = composer_focused.get_untracked();
                                send_q();
                                if keep_focus {
                                    composer_input_ref.focus();
                                }
                            })
                    };
                    let make_steer_btn = move |steer_fn: Rc<dyn Fn()>| {
                        press_target()
                            .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .accessibility_label(Some(SharedString::from("Steer")))
                            .child(
                                view()
                                    .w(px(36.))
                                    .h(px(36.))
                                    .rounded_full()
                                    .bg(SELECTED)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(icon_tinted(Icon::Zap, ACCENT).w(px(16.)).h(px(16.))),
                            )
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                let keep_focus = composer_focused.get_untracked();
                                steer_fn();
                                if keep_focus {
                                    composer_input_ref.focus();
                                }
                            })
                    };
                    let has_draft = move || {
                        !draft.with(|d| d.trim().is_empty()) || !attached_images.with(Vec::is_empty)
                    };
                    if queued_stop || stopping {
                        if has_draft() {
                            return make_queue_btn(send_cb).into_element();
                        }
                        return compact_stop(true, Rc::new(|| {})).into_element();
                    }
                    if is_streaming.get() {
                        let steer_btn_cb = steer_btn.clone();
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .flex_shrink_0()
                            .child(when(has_draft, move || {
                                let send_q = send_cb.clone();
                                let steer_s = steer_btn_cb.clone();
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_0p5()
                                    .flex_shrink_0()
                                    .child(make_steer_btn(steer_s))
                                    .child(make_queue_btn(send_q))
                            }))
                            .child(compact_stop(
                                false,
                                Rc::new(move || {
                                    trigger_haptic(Haptic::Selection);
                                    chat_state::cancel_streaming(ui, tid_stop.clone());
                                }),
                            ))
                            .into_element();
                    }
                    let can_send = move || {
                        !draft.with(|d| d.trim().is_empty()) || !attached_images.with(Vec::is_empty)
                    };
                    press_target()
                        .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.82).scale(0.96))
                        .disabled(move || !can_send())
                        .accessibility_label(Some(SharedString::from("Send")))
                        .child(
                            view()
                                .app_class(motion::COLOR_TRANSITION)
                                .w(px(36.))
                                .h(px(36.))
                                .rounded_full()
                                .bg(move || {
                                    if can_send() {
                                        ACCENT_FILL.resolve()
                                    } else {
                                        INSET.resolve()
                                    }
                                })
                                .items_center()
                                .justify_center()
                                .pointer_events(PointerEvents::None)
                                .child(dynamic(move || {
                                    icon_tinted(
                                        Icon::ArrowUp,
                                        if can_send() { ON_ACCENT } else { MUTED },
                                    )
                                    .w(px(17.))
                                    .h(px(17.))
                                    .into_element()
                                })),
                        )
                        .on_press(move |_: &()| {
                            let keep_focus = composer_focused.get_untracked();
                            send_cb();
                            if keep_focus {
                                composer_input_ref.focus();
                            }
                        })
                        .into_element()
                });
                let input_wrap = view()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .justify_center()
                    .style_with(move |s| {
                        if supports_image {
                            s.pl_0p5()
                        } else {
                            s.pl_3p5()
                        }
                    })
                    .child(
                        nsh_base::input()
                            .element_ref(&composer_input_ref)
                            .app_class("canban-composer-ta")
                            .label("Chat message")
                            .value(move || draft.get())
                            .on_change(move |v: &str| {
                                let owned = v.to_owned();
                                draft.set(owned.clone());
                                ui.chats.composer.drafts_by_thread.update(|m| {
                                    if owned.is_empty() {
                                        m.remove(&tid_draft);
                                    } else {
                                        m.insert(tid_draft.clone(), owned);
                                    }
                                });
                            })
                            .on_focus(move |_: &()| composer_focused.set(true))
                            .on_blur(move |_: &()| composer_focused.set(false))
                            .multiline(true)
                            .auto_fill(nsh_core::AutoFill::Off)
                            .submit_behavior(SubmitBehavior::Newline)
                            .placeholder(move || composer_placeholder.get())
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .max_h(px(110.))
                            .py_0()
                            .text_size(px(MOBILE_BODY))
                            .line_height(px(21.))
                            .text_color(TEXT),
                    );
                let tid_for_snippets = thread_id.clone();
                let pinned_strip = {
                    let tid_pin = tid_for_snippets.clone();
                    let tid_pin_memo = tid_pin.clone();
                    let trigger_active = computed(move || {
                        let text = draft.get();
                        detect_composer_trigger(&text).is_some()
                    });
                    let pinned_chips = computed(move || {
                        ui.snapshot.with(|snap| {
                            let pid =
                                crate::snippets::active_thread_project_id(snap, &tid_pin_memo);
                            crate::snippets::pinned_chips_for_context(
                                &snap.prompt_snippets,
                                pid.as_deref(),
                                crate::snippets::MAX_PINNED_CHIPS,
                            )
                        })
                    });
                    dynamic(move || {
                        if trigger_active.get() {
                            return view().hidden().into_element();
                        }
                        let chips = pinned_chips.get();
                        if chips.is_empty() {
                            return view().hidden().into_element();
                        }
                        let mut row = view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .gap_1p5();
                        for chip in chips {
                            let tid_send = tid_pin.clone();
                            let body_send = chip.body.clone();
                            row = row.child(
                                press_target()
                                    .min_h(px(44.))
                                    .max_w(px(160.))
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.72).scale(0.98))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        if let chat_state::DirectSendOutcome::Blocked(reason) =
                                            chat_state::send_or_queue_text(
                                                ui,
                                                tid_send.clone(),
                                                body_send.clone(),
                                            )
                                        {
                                            let _ = ui.operation_error.try_set(reason);
                                        }
                                    })
                                    .child(
                                        view()
                                            .h(px(30.))
                                            .max_w(Percentage(1.0))
                                            .min_w(px(0.))
                                            .px_2p5()
                                            .rounded_full()
                                            .bg(SURFACE)
                                            .overflow_hidden()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .pointer_events(PointerEvents::None)
                                            .child(
                                                icon_tinted(Icon::Pin, ACCENT)
                                                    .w(px(11.5))
                                                    .h(px(11.5))
                                                    .flex_shrink_0(),
                                            )
                                            .child(
                                                text(chip.title)
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            ),
                                    ),
                            );
                        }
                        row.into_element()
                    })
                };
                let composer_utility_row = {
                    let pill_state = computed(move || {
                        model.with(|m| {
                            (
                                m.external_channel.is_some(),
                                m.session.agent.clone(),
                                m.acp_label.clone(),
                            )
                        })
                    });
                    let tid_btn = tid_for_snippets.clone();
                    let tid_wf_memo = tid_btn.clone();
                    let wf_ctx_memo = computed(move || {
                        ui.snapshot.with(|snap| {
                            crate::workflow_trigger::workflow_trigger_context_for_thread(
                                snap,
                                &tid_wf_memo,
                            )
                        })
                    });
                    dynamic(move || {
                        let (is_external, agent, acp_label) = pill_state.get();
                        let show_model = !is_external && !acp_label.trim().is_empty();
                        let tid_open = tid_btn.clone();
                        let wf_ctx_opt = wf_ctx_memo.get();
                        let snippets_btn = press_target()
                            .app_class(motion::CONTROL_TRANSITION)
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72).scale(0.96))
                            .accessibility_label(Some(SharedString::from("Snippets")))
                            .child(
                                view()
                                    .w(px(30.))
                                    .h(px(30.))
                                    .rounded_full()
                                    .bg(SURFACE)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(
                                        icon_tinted(Icon::Bookmark, MUTED).w(px(14.)).h(px(14.)),
                                    ),
                            )
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                quick_model_picker_open.set(false);
                                let pid = ui.snapshot.with_untracked(|snap| {
                                    crate::snippets::active_thread_project_id(snap, &tid_open)
                                });
                                state.open_sheet(MobileSheet::Snippets {
                                    thread_id: Some(tid_open.clone()),
                                    project_id: pid,
                                    initial_body: None,
                                });
                            });
                        let workflow_btn = wf_ctx_opt.map(|ctx| {
                            let tid_w = tid_btn.clone();
                            press_target()
                                .app_class(motion::CONTROL_TRANSITION)
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .active(|s| s.opacity(0.72).scale(0.96))
                                .accessibility_label(Some(SharedString::from("Run workflow")))
                                .child(
                                    view()
                                        .w(px(30.))
                                        .h(px(30.))
                                        .rounded_full()
                                        .bg(SURFACE)
                                        .items_center()
                                        .justify_center()
                                        .pointer_events(PointerEvents::None)
                                        .child(
                                            icon_tinted(Icon::Trigger, MUTED).w(px(14.)).h(px(14.)),
                                        ),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    quick_model_picker_open.set(false);
                                    state.open_sheet(MobileSheet::WorkflowTrigger {
                                        thread_id: tid_w.clone(),
                                        project_id: ctx.project_id.clone(),
                                        is_conversation: ctx.is_conversation,
                                    });
                                })
                        });
                        let right_controls = view()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .flex_shrink_0()
                            .children(workflow_btn)
                            .child(snippets_btn);
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(if show_model {
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .flex_1()
                                    .min_h(px(44.))
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .justify_start()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.72).scale(0.98))
                                    .accessibility_label(Some(SharedString::from(
                                        "Quick switch model",
                                    )))
                                    .child(
                                        view()
                                            .h(px(30.))
                                            .max_w(Percentage(1.0))
                                            .min_w(px(0.))
                                            .px_2p5()
                                            .rounded_full()
                                            .bg(SURFACE)
                                            .overflow_hidden()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .pointer_events(PointerEvents::None)
                                            .child(
                                                icon_tinted(
                                                    crate::runtimes::agent_icon(&agent),
                                                    MUTED,
                                                )
                                                .w(px(13.))
                                                .h(px(13.))
                                                .flex_shrink_0(),
                                            )
                                            .child(
                                                text(acp_label)
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            )
                                            .child(
                                                icon_tinted(Icon::ChevronDown, MUTED)
                                                    .w(px(12.))
                                                    .h(px(12.))
                                                    .flex_shrink_0(),
                                            ),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        state.close_sheet();
                                        let host_id = model.with_untracked(|m| m.host_id.clone());
                                        open_quick_model_picker(
                                            ui,
                                            &host_id,
                                            quick_model_picker_open,
                                        );
                                    })
                                    .into_element()
                            } else {
                                view().flex_1().into_element()
                            })
                            .child(right_controls)
                            .into_element()
                    })
                };
                view()
                    .app_class("canban-mobile-bottom-safe")
                    .label("Chat composer")
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pt_0p5()
                    .pb(bottom_pad)
                    .bg(BACKGROUND)
                    .gap_0p5()
                    .child(pinned_strip)
                    .child(composer_utility_row)
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(46.))
                            .rounded(px(RADIUS))
                            .bg(SURFACE)
                            .border_1()
                            .app_class(motion::COLOR_TRANSITION)
                            .border_color(move || {
                                if composer_focused.get() {
                                    ACCENT.resolve()
                                } else {
                                    BORDER.resolve()
                                }
                            })
                            .overflow_hidden()
                            .pl_1()
                            .pr_1()
                            .flex_row()
                            .items_end()
                            .gap_0p5()
                            .children(attach_btn)
                            .child(input_wrap)
                            .child(trailing_action),
                    )
                    .into_element()
            })
        })
        .into_element()
    }
}
