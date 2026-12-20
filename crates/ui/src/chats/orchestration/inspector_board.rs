use super::inline::{desktop_live_relative_time_el, inset_chip};
use super::model::*;
use super::rpc::*;
use crate::chats::state;
use crate::presenter::Ui;
use canban_types::SwarmBoardMessageRecord;
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq)]
struct BoardFeedView {
    loading_initial: bool,
    error: String,
    has_more: bool,
    loading_older: bool,
    oldest_seq: u64,
    messages: Vec<SwarmBoardMessageRecord>,
}

pub(super) fn render_inspector_board_tab(ui: Ui, thread_id: String) -> View {
    let orch = ui.chats.orchestration;
    let scroll_ref = element_ref();
    let last_layout_height = stored(0.0_f32);
    let show_latest = signal(false);
    let scrolled_base_seq = signal(0u64);

    let swarm_is_live = computed(move || {
        orch.swarm_data
            .with(|d| d.swarm.as_ref().is_some_and(|s| s.status.is_active()))
    });

    let unread_below = computed(move || {
        if !show_latest.get() {
            return 0;
        }
        let base = scrolled_base_seq.get();
        let head = orch.board_data.with(|b| b.head_seq);
        if base > 0 {
            head.saturating_sub(base)
        } else {
            0
        }
    });

    let board_feed: Memo<BoardFeedView> = computed(move || {
        let worker_filter = orch.board_worker_filter.get();
        orch.board_data.with(|data| {
            let messages = data
                .messages
                .iter()
                .filter(|m| board_message_matches_worker_filter(m, worker_filter.as_deref()))
                .cloned()
                .collect();
            BoardFeedView {
                loading_initial: data.loading && data.messages.is_empty(),
                error: data.error.clone(),
                has_more: data.has_more,
                loading_older: data.loading_older,
                oldest_seq: data.messages.first().map(|m| m.seq).unwrap_or(1),
                messages,
            }
        })
    });

    let tid_feed = thread_id.clone();
    let list = scroll()
        .element_ref(&scroll_ref)
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .on_scroll(move |ev: &ScrollEvent| {
            let dist = ev.content_size.height.0 - ev.offset.y.0 - ev.size.height.0;
            let cur_follow = orch.board_follow.with(|f| *f);
            let near_bottom = canban_types::next_chat_follow_state(cur_follow, dist, 48.0);
            if near_bottom != cur_follow {
                orch.board_follow.replace(near_bottom);
                if !near_bottom {
                    let cur_head = orch.board_data.with_untracked(|b| b.head_seq);
                    scrolled_base_seq.set(cur_head);
                } else {
                    scrolled_base_seq.set(0);
                }
            }
            let want_pill = !near_bottom && ev.content_size.height.0 > ev.size.height.0 + 48.0;
            if show_latest.get_untracked() != want_pill {
                if want_pill && scrolled_base_seq.get_untracked() == 0 {
                    let cur_head = orch.board_data.with_untracked(|b| b.head_seq);
                    scrolled_base_seq.set(cur_head);
                } else if !want_pill {
                    scrolled_base_seq.set(0);
                }
                show_latest.set(want_pill);
            }
        })
        .child(
            view()
                .w_full()
                .on_layout(move |bounds: &Bounds<Points>| {
                    let next_h = bounds.size.height.0;
                    let prev_h = last_layout_height.with(|h| *h);
                    if (next_h - prev_h).abs() > 0.5 {
                        last_layout_height.replace(next_h);
                        if orch.board_follow.with(|f| *f) {
                            scroll_ref.scroll_to_end(false);
                        }
                    }
                })
                .child(dynamic(move || {
                    let feed = board_feed.get();
                    let mut col = view().w_full().min_w(px(0.)).bg(BACKGROUND);

                    if feed.loading_initial {
                        return col
                            .px_3()
                            .py_2p5()
                            .child(muted("Loading…").text_size(px(12.)))
                            .into_element();
                    }
                    if !feed.error.is_empty() {
                        col = col.child(
                            view()
                                .w_full()
                                .px_3()
                                .py_2()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(label(feed.error).text_size(px(12.)).text_color(DANGER)),
                        );
                    }
                    if feed.has_more {
                        let oldest = feed.oldest_seq;
                        let load_label = if feed.loading_older {
                            "Loading…".to_owned()
                        } else if oldest > 1 {
                            format!("↑ Load older (#1–#{})", oldest - 1)
                        } else {
                            "↑ Load older".to_owned()
                        };
                        col = col.child(
                            view()
                                .w_full()
                                .px_3()
                                .py_1p5()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    compact_action(load_label, Variant::Quiet, move |_| {
                                        load_older_board_messages(ui);
                                    })
                                    .disabled(feed.loading_older),
                                ),
                        );
                    }

                    if feed.messages.is_empty() {
                        return col
                            .px_3()
                            .py_4()
                            .child(muted("No messages").text_size(px(12.)))
                            .into_element();
                    }

                    for msg in &feed.messages {
                        let rail_color = board_message_rail_color(msg);
                        let sender_clean = msg.sender.trim().trim_start_matches('@');
                        let sender_handle = normalize_handle(&msg.sender);
                        let sender_is_coord = sender_handle == "coordinator";
                        let is_done = board_message_is_done(msg);
                        let is_attn = board_message_is_attention(msg);
                        let kind_clean = msg.kind.trim();
                        let show_kind_chip = !kind_clean.is_empty()
                            && !kind_clean.eq_ignore_ascii_case("message")
                            && !kind_clean.eq_ignore_ascii_case("post")
                            && !is_done;

                        let sender_btn = press_target()
                            .px_1()
                            .py(px(1.))
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .min_w(px(0.))
                            .on_press(move || {
                                let sender_run_id = orch.swarm_data.with_untracked(|d| {
                                    d.roster
                                        .iter()
                                        .find(|w| {
                                            w.roster_name.as_deref().is_some_and(|rn| {
                                                normalize_handle(rn) == sender_handle
                                            })
                                        })
                                        .or_else(|| {
                                            d.roster.iter().find(|w| {
                                                normalize_handle(&w.role) == sender_handle
                                            })
                                        })
                                        .map(|w| w.id.clone())
                                });
                                if let Some(rid) = sender_run_id {
                                    select_transcript_worker(ui, rid);
                                } else {
                                    orch.board_worker_filter.update(|cur| {
                                        if cur.as_deref() == Some(sender_handle.as_str()) {
                                            *cur = None;
                                        } else {
                                            *cur = Some(sender_handle.clone());
                                        }
                                    });
                                }
                            })
                            .child(
                                label(format!("@{sender_clean}"))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if sender_is_coord { ACCENT } else { TEXT })
                                    .truncate()
                                    .min_w(px(0.)),
                            );

                        let mut left_hdr = view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w(px(0.))
                            .flex_1()
                            .child(
                                muted(format!("#{}", msg.seq))
                                    .font_family(MONO_FONT)
                                    .text_size(px(10.5))
                                    .tabular_nums()
                                    .flex_shrink_0(),
                            )
                            .child(sender_btn);

                        if is_done {
                            left_hdr = left_hdr.child(
                                view()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(SUCCESS_SURFACE)
                                    .flex_shrink_0()
                                    .child(
                                        text("done")
                                            .text_size(px(10.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(SUCCESS),
                                    ),
                            );
                        } else if show_kind_chip {
                            left_hdr = left_hdr.child(inset_chip(
                                kind_clean.to_owned(),
                                if is_attn { ATTENTION } else { MUTED },
                            ));
                        }

                        let header_row = view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(left_hdr)
                            .children(desktop_live_relative_time_el(ui, msg.created_at));

                        let mut msg_body = view()
                            .flex_1()
                            .min_w(px(0.))
                            .pl_2p5()
                            .pr_3()
                            .py_2()
                            .gap_1()
                            .child(header_row);

                        if !msg.mentions.is_empty() {
                            let mut mentions_row = view()
                                .w_full()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_1();
                            for m in &msg.mentions {
                                let m_clean = m.trim().trim_start_matches('@');
                                if m_clean.is_empty() {
                                    continue;
                                }
                                let m_handle = normalize_handle(m_clean);
                                let is_special = matches!(m_handle.as_str(), "coordinator" | "all");
                                let m_toggle = m_handle.clone();
                                mentions_row = mentions_row.child(
                                    press_target()
                                        .px_1()
                                        .py(px(1.))
                                        .rounded(px(3.5))
                                        .bg(if is_special { SELECTED } else { INSET })
                                        .hover(|s| s.bg(SELECTED))
                                        .focus(|s| s.border_1().border_color(ACCENT))
                                        .on_press(move || {
                                            if m_toggle == "all" {
                                                orch.board_worker_filter.set(None);
                                            } else {
                                                orch.board_worker_filter.update(|cur| {
                                                    if cur.as_deref() == Some(m_toggle.as_str()) {
                                                        *cur = None;
                                                    } else {
                                                        *cur = Some(m_toggle.clone());
                                                    }
                                                });
                                            }
                                        })
                                        .child(
                                            text(format!("@{m_clean}"))
                                                .font_family(MONO_FONT)
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_special {
                                                    ACCENT
                                                } else {
                                                    MUTED
                                                }),
                                        ),
                                );
                            }
                            msg_body = msg_body.child(mentions_row);
                        }

                        msg_body = msg_body.child(crate::chats::view::chat_rich_reader_pub(
                            ui, &tid_feed, &msg.text,
                        ));
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .items_stretch()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    view()
                                        .w(px(2.))
                                        .flex_shrink_0()
                                        .self_stretch()
                                        .bg(rail_color),
                                )
                                .child(msg_body),
                        );
                    }
                    col.into_element()
                })),
        );

    // Compact Bottom Steer Bar (only when swarm is live; narrow Memo so updates never drop focus).
    let tid_steer = thread_id;
    let steer_bar = dynamic(move || {
        if !swarm_is_live.get() {
            return view().into_element();
        }
        let tid_submit = tid_steer.clone();
        let tid_send = tid_steer.clone();
        let dispatch_steer = move |target_tid: &str| {
            let txt = orch.swarm_steer_draft.get_untracked();
            let trimmed = txt.trim().to_owned();
            if trimmed.is_empty() || target_tid.is_empty() {
                return;
            }
            orch.swarm_steer_draft.set(String::new());
            state::send_payload(
                ui,
                target_tid.to_owned(),
                trimmed,
                Vec::new(),
                "chat.steer",
                false,
            );
        };
        let dispatch_enter = dispatch_steer;
        view()
            .w_full()
            .px_2p5()
            .py_1p5()
            .bg(BACKGROUND)
            .border_t_1()
            .border_color(BORDER)
            .flex_row()
            .items_center()
            .gap_1p5()
            .flex_shrink_0()
            .child(
                nsh_base::input()
                    .value(move || orch.swarm_steer_draft.get())
                    .on_change(move |v: &str| orch.swarm_steer_draft.set(v.to_owned()))
                    .on_submit(move |_: &str| dispatch_enter(&tid_submit))
                    .placeholder("Post to board…")
                    .flex_1()
                    .min_w(px(0.))
                    .h(px(26.))
                    .px_2()
                    .rounded(px(5.))
                    .bg(INSET)
                    .text_size(px(11.5))
                    .text_color(TEXT),
            )
            .child(
                compact_action("Send", Variant::Primary, move |_| {
                    dispatch_steer(&tid_send);
                })
                .disabled(move || {
                    orch.swarm_steer_draft.with(|s| s.trim().is_empty())
                        || ui.is_method_pending("chat.steer")
                }),
            )
            .into_element()
    });

    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(list)
        .child(when(
            move || show_latest.get(),
            move || {
                let bottom_offset = if swarm_is_live.get_untracked() {
                    px(50.)
                } else {
                    px(12.)
                };
                view()
                    .absolute()
                    .bottom(bottom_offset)
                    .right(px(12.))
                    .child(
                        press_target()
                            .h(px(24.))
                            .px_2p5()
                            .rounded(px(12.))
                            .bg(SELECTED)
                            .border_1()
                            .border_color(BORDER)
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                show_latest.set(false);
                                scrolled_base_seq.set(0);
                                orch.board_follow.replace(true);
                                scroll_ref.scroll_to_end(false);
                            })
                            .child(
                                text(move || {
                                    let n = unread_below.get();
                                    if n > 0 {
                                        format!("↓ {n} new")
                                    } else {
                                        "↓ Latest".to_owned()
                                    }
                                })
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ACCENT)
                                .tabular_nums(),
                            ),
                    )
            },
        ))
        .child(steer_bar)
}
