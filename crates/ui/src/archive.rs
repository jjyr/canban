//! Unified Archive screen for archived Conversations and archived Cards.
//! Search is local/debounced; opening archived history does not launch Agents.
pub mod model;

use crate::{
    drafts::{capture_scroll, scroll_position},
    presenter::*,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

const CARDS_TAB_MARKER: &str = "__tab:cards";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveTab {
    Conversations,
    Cards,
}

pub fn active_tab(ui: Ui) -> ArchiveTab {
    ui.archive.folds.with(|folds| {
        if folds.contains(CARDS_TAB_MARKER) {
            ArchiveTab::Cards
        } else {
            ArchiveTab::Conversations
        }
    })
}

pub fn set_tab(ui: Ui, tab: ArchiveTab) {
    ui.archive.folds.update(|folds| match tab {
        ArchiveTab::Conversations => {
            folds.remove(CARDS_TAB_MARKER);
        }
        ArchiveTab::Cards => {
            folds.insert(CARDS_TAB_MARKER.to_owned());
        }
    });
}

pub fn open_conversations(ui: Ui) {
    set_tab(ui, ArchiveTab::Conversations);
    ui.navigate("archive");
}

pub fn open_cards(ui: Ui) {
    set_tab(ui, ArchiveTab::Cards);
    ui.navigate("archive");
}

pub fn screen(ui: Ui) -> impl IntoElement {
    let tab = computed(move || active_tab(ui));
    let query = input::debounced(ui.archive.query, std::time::Duration::from_millis(120));
    let searching = computed(move || !query.get().trim().is_empty());

    let conv_total = computed(move || {
        ui.snapshot
            .with(|s| model::conversation_entries(s, "").len())
    });
    let card_total = computed(move || {
        let local_tags = ui.local_tags.get();
        let project = ui.project.get();
        ui.snapshot
            .with(|s| model::project_entries_with_tags(s, &local_tags, &project, "").len())
    });

    let conversations = computed(move || {
        let q = query.get();
        ui.snapshot.with(|s| model::conversation_entries(s, &q))
    });
    let archived_cards = computed(move || {
        let local_tags = ui.local_tags.get();
        let project = ui.project.get();
        let q = query.get();
        ui.snapshot
            .with(|s| model::project_entries_with_tags(s, &local_tags, &project, &q))
    });

    let tab_bar = view()
        .w_full()
        .max_w(px(1000.))
        .flex_row()
        .items_center()
        .gap_4()
        .border_b_1()
        .border_color(BORDER)
        .child(tab_button(
            move || format!("Conversations ({})", conv_total.get()),
            move || tab.get() == ArchiveTab::Conversations,
            move || set_tab(ui, ArchiveTab::Conversations),
        ))
        .child(tab_button(
            move || format!("Cards ({})", card_total.get()),
            move || tab.get() == ArchiveTab::Cards,
            move || set_tab(ui, ArchiveTab::Cards),
        ));

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .p_5()
        .gap_4()
        .child(tab_bar)
        .child(dynamic(move || match tab.get() {
            ArchiveTab::Conversations => {
                conversations_tab(ui, conversations, searching).into_element()
            }
            ArchiveTab::Cards => cards_tab(ui, archived_cards, searching).into_element(),
        }))
}

fn tab_button(
    text: impl IntoReactive<SharedString> + 'static,
    selected: impl Fn() -> bool + Copy + 'static,
    on_select: impl Fn() + 'static,
) -> impl IntoElement {
    press_target()
        .pb_2()
        .px_1()
        .bg(CLEAR)
        .border_b_1()
        .border_color(move || if selected() { ACCENT } else { CLEAR })
        .focus(|s| s.ring(px(1.)).ring_color(ACCENT))
        .on_press(move |_: &()| on_select())
        .child(
            label(text)
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .style_when(selected, |s| s.font_weight(FontWeight::SEMIBOLD))
                .text_color(move || if selected() { TEXT } else { MUTED }),
        )
}

fn search_row(ui: Ui, placeholder: &'static str) -> impl IntoElement {
    view()
        .flex_row()
        .w_full()
        .max_w(px(1000.))
        .gap_2()
        .items_center()
        .min_w(px(0.))
        .child(
            field(ui.archive.query, placeholder)
                .label("Search archive")
                .flex_1()
                .min_w(px(0.)),
        )
        .child(when(
            move || !ui.archive.query.get().is_empty(),
            move || {
                chrome_button(Icon::Close, "Clear archive search", move |_| {
                    ui.archive.query.set(String::new())
                })
            },
        ))
}

fn conversations_tab(
    ui: Ui,
    entries: Memo<Vec<model::ConversationEntry>>,
    searching: Memo<bool>,
) -> impl IntoElement {
    let scroll_key = "archive:conversations".to_owned();
    let scroll_capture_key = scroll_key.clone();
    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .gap_3()
        .child(search_row(ui, "Search archived Conversations or Projects…"))
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.))
                .content_offset(scroll_position(ui, &scroll_key))
                .on_scroll(move |e: &ScrollEvent| capture_scroll(ui, scroll_capture_key.clone(), e))
                .child(
                    view()
                        .w_full()
                        .max_w(px(1000.))
                        .min_w(px(0.))
                        .child(when(
                            move || entries.get().is_empty(),
                            move || {
                                view().py_5().child(muted(move || {
                                    if searching.get() {
                                        "No matching archived Conversations"
                                    } else {
                                        "No archived Conversations"
                                    }
                                }))
                            },
                        ))
                        .child(each(
                            move || entries.get(),
                            |e| e.thread_id.clone(),
                            move |entry, _| dynamic(move || conversation_row(ui, entry.get())),
                        )),
                ),
        )
}

fn conversation_row(ui: Ui, entry: model::ConversationEntry) -> impl IntoElement {
    let tid_open = entry.thread_id.clone();
    let tid_restore = entry.thread_id.clone();
    let tid_delete = entry.thread_id.clone();
    let tid_pending = entry.thread_id.clone();
    let pending = computed(move || ui.is_entity_mutating(&tid_pending));
    let confirm_delete = signal(false);

    let ts = if entry.last_message_at > 0 {
        entry.last_message_at
    } else {
        entry.created_at
    };
    let meta = format!(
        "{} · {}",
        entry.scope_label,
        crate::components::activity::age(ts)
    );
    let title = entry.title.clone();

    let mut content = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_0p5()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(
                    label(title.clone())
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .min_w(px(0.))
                        .flex_1(),
                )
                .child(muted(meta).text_size(px(11.5)).flex_shrink_0()),
        );
    if let Some(preview) = entry.last_preview {
        content = content.child(muted(preview).text_size(px(12.)).truncate().min_w(px(0.)));
    }

    let main = press_target()
        .flex_1()
        .min_w(px(0.))
        .items_start()
        .py_3()
        .px_2()
        .bg(CLEAR)
        .focus(|s| s.ring(px(1.)).ring_color(ACCENT))
        .accessibility_label(format!("Open archived Conversation {title}"))
        .child(content)
        .on_press(move |_: &()| crate::chats::state::open_thread(ui, tid_open.clone()))
        .into_element();

    let actions = view()
        .flex_row()
        .items_center()
        .gap_1()
        .pr_1()
        .flex_shrink_0()
        .child(
            compact_action("Restore", Variant::Quiet, move |_| {
                crate::chats::state::update_conversation(
                    ui,
                    tid_restore.clone(),
                    None,
                    Some(false),
                    None,
                    None,
                );
            })
            .disabled(move || pending.get()),
        )
        .child(dynamic(move || {
            if confirm_delete.get() {
                let tid_del = tid_delete.clone();
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        compact_action("Confirm", Variant::Danger, move |_| {
                            confirm_delete.set(false);
                            crate::chats::state::delete_conversation(ui, tid_del.clone());
                        })
                        .disabled(move || pending.get()),
                    )
                    .child(compact_action("Cancel", Variant::Quiet, move |_| {
                        confirm_delete.set(false);
                    }))
                    .into_element()
            } else {
                compact_action("Delete", Variant::Quiet, move |_| {
                    confirm_delete.set(true);
                })
                .disabled(move || pending.get())
                .into_element()
            }
        }));

    view()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_2()
        .border_b_1()
        .border_color(BORDER)
        .hover(|s| s.bg(CARD_HOVER))
        .opacity(move || if pending.get() { 0.65_f32 } else { 1.0_f32 })
        .child(main)
        .child(actions)
}

fn cards_tab(ui: Ui, archived: Memo<Vec<model::Entry>>, searching: Memo<bool>) -> impl IntoElement {
    let scroll_key = format!("archive:list:{}", ui.project.get_untracked());
    let scroll_capture_key = scroll_key.clone();
    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .gap_3()
        .child(search_row(
            ui,
            "Search archived Cards, #tags, numbers or Agents…",
        ))
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.))
                .content_offset(scroll_position(ui, &scroll_key))
                .on_scroll(move |e: &ScrollEvent| capture_scroll(ui, scroll_capture_key.clone(), e))
                .child(
                    view()
                        .w_full()
                        .max_w(px(1000.))
                        .min_w(px(0.))
                        .child(when(
                            move || archived.get().is_empty(),
                            move || {
                                view().py_5().child(muted(move || {
                                    if searching.get() {
                                        "No matching archived Cards"
                                    } else {
                                        "No archived Cards"
                                    }
                                }))
                            },
                        ))
                        .child(each(
                            move || archived.get(),
                            |e| e.card.id.clone(),
                            move |entry, _| dynamic(move || card_row(ui, entry.get())),
                        )),
                ),
        )
}

fn card_row(ui: Ui, entry: model::Entry) -> impl IntoElement {
    let card = entry.card;
    let archive_error = card.archive_error.clone();
    let resolved = card.resolved();
    let id = card.id.clone();
    let title = format!("#{} {}", card.number, card.title);
    let timestamp = card.archived_at.unwrap_or(card.created_at);
    let agents = entry.agents.join(" · ");
    let tag_meta = crate::tags::format_summary(&entry.tags, crate::tags::MAX_BOARD_TILE_TAGS);
    let meta = format!(
        "Archived {}{}{}{}",
        crate::components::activity::age(timestamp),
        tag_meta,
        if agents.is_empty() { "" } else { " · " },
        agents
    );
    let mut header = view()
        .flex_row()
        .items_center()
        .gap_2()
        .min_w(px(0.))
        .child(
            label(title.clone())
                .font_weight(FontWeight::MEDIUM)
                .truncate()
                .min_w(px(0.)),
        );
    if resolved {
        header = header.child(status("Resolved", Tone::Success));
    }
    let content = view()
        .min_w(px(0.))
        .gap_1()
        .child(header)
        .child(muted(meta).truncate().min_w(px(0.)));
    let main = canban_ui_kit::press_target()
        .flex_1()
        .min_w(px(0.))
        .items_start()
        .py_3()
        .px_2()
        .bg(CLEAR)
        .focus(|s| s.ring(px(1.)).ring_color(ACCENT))
        .accessibility_label(format!("Open archived Card {title}"))
        .child(content)
        .on_press(move |_: &()| ui.open_card(id.clone()))
        .into_element();
    let mut item = view()
        .min_w(px(0.))
        .border_b_1()
        .border_color(BORDER)
        .hover(|s| s.bg(CARD_HOVER))
        .child(
            view()
                .flex_row()
                .gap_2()
                .items_center()
                .min_w(px(0.))
                .child(main)
                .child({
                    let cid = card.id.clone();
                    view().pr_1().flex_shrink_0().child(
                        compact_action("Restore", Variant::Quiet, move |_| {
                            crate::card_actions::apply(
                                ui,
                                card.clone(),
                                crate::card_actions::Action::Restore,
                            )
                        })
                        .disabled(move || ui.is_entity_mutating(&cid)),
                    )
                }),
        );
    if let Some(error) = archive_error {
        item = item.child(notice(error, Tone::Attention));
    }
    item
}
