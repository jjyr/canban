//! Compact Card reader: two-row header, scrolling context and activity timeline.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod attachments;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod changes;
#[cfg(not(target_arch = "wasm32"))]
mod details;
#[cfg(not(target_arch = "wasm32"))]
mod header;
pub mod quick_merge;
pub(crate) mod resolve;
#[cfg(not(target_arch = "wasm32"))]
mod task;
#[cfg(not(target_arch = "wasm32"))]
pub mod terminal;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod timeline;
#[cfg(not(target_arch = "wasm32"))]
mod workflow;

#[cfg(not(target_arch = "wasm32"))]
use crate::drafts::*;
use crate::presenter::*;
use canban_ui_kit::{tokens::*, *};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use header::{advance_stage, next_stage_for_ui};
use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::{TouchEvent, TouchPhase};
#[cfg(target_arch = "wasm32")]
pub(crate) use quick_merge::start as quick_merge_start;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use quick_merge::{
    busy as quick_merge_busy, eligible as quick_merge_eligible, start as quick_merge_start,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use resolve::{
    ResolveConfirm, busy as resolve_busy, reopen as resolve_reopen, start as resolve_start,
};
#[cfg(target_arch = "wasm32")]
pub(crate) use resolve::{ResolveConfirm, reopen as resolve_reopen, start as resolve_start};

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
pub(super) struct Reading {
    scroll: ElementRef,
    content: ElementRef,
    follow: Signal<bool>,
    unread: Signal<usize>,
    reader: crate::reminders::Reader,
    revealed_request: Stored<String>,
    jump_ready: Signal<bool>,
}
#[cfg(not(target_arch = "wasm32"))]
impl Reading {
    /// Layout callbacks are parent-relative. Compare measured root positions
    /// to the scroll content root, so nesting never changes history coordinates.
    async fn bounds(self, target: ElementRef) -> Option<Bounds<Points>> {
        let target = target.measure();
        let content = self.content.measure();
        let target = target.await?;
        let content = content.await?;
        Some(Bounds {
            origin: Point::new(
                target.page.x - content.page.x,
                target.page.y - content.page.y,
            ),
            size: target.frame.size,
        })
    }

    fn latest(self) {
        if self.follow.try_get().is_none() {
            return;
        }
        self.follow.set(true);
        self.unread.set(0);
        self.scroll.scroll_to_end(false);
    }
    fn top(self) {
        self.follow.set(false);
        self.scroll.scroll_to(Point::default(), false);
    }
    pub(super) fn pause_follow(self) {
        if self.follow.try_get().is_some() {
            self.follow.set(false);
        }
    }
}
#[cfg(not(target_arch = "wasm32"))]
pub fn at(ui: Ui, id: String) -> impl IntoElement {
    if std::env::var_os("CANBAN_MOTION_TRACE").is_some() {
        eprintln!("motion card mounted id={id}");
    }
    let view_id = signal(id);
    let view_card = computed(move || {
        let cid = view_id.get();
        ui.snapshot
            .with(|s| s.cards.iter().find(|c| c.id == cid).cloned())
    });
    screen(Ui {
        card_view: Some(view_id),
        card_view_card: Some(view_card),
        ..ui
    })
}
#[cfg(not(target_arch = "wasm32"))]
struct EmbeddedHeader {
    on_back: Option<std::rc::Rc<dyn Fn()>>,
    on_expand: std::rc::Rc<dyn Fn()>,
}

#[cfg(not(target_arch = "wasm32"))]
pub fn embedded_task_panel(
    ui: Ui,
    id: String,
    on_back: Option<std::rc::Rc<dyn Fn()>>,
    on_expand: std::rc::Rc<dyn Fn()>,
) -> impl IntoElement {
    let view_id = signal(id);
    let view_card = computed(move || {
        let cid = view_id.get();
        ui.snapshot
            .with(|s| s.cards.iter().find(|c| c.id == cid).cloned())
    });
    screen_inner(
        Ui {
            card_view: Some(view_id),
            card_view_card: Some(view_card),
            ..ui
        },
        Some(EmbeddedHeader { on_back, on_expand }),
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn screen(ui: Ui) -> impl IntoElement {
    screen_inner(ui, None)
}

#[cfg(not(target_arch = "wasm32"))]
fn screen_inner(ui: Ui, embedded: Option<EmbeddedHeader>) -> impl IntoElement {
    let is_embedded = embedded.is_some();
    let Some(card) = ui.current_card() else {
        return view().child(muted("Select a Task")).into_element();
    };
    let id = card.id.clone();
    let key = format!("card:{id}");
    let scroll_key = format!("card:{id}:content");
    let saved = scroll_position(ui, &scroll_key);
    let reading = Reading {
        scroll: element_ref(),
        content: element_ref(),
        follow: signal(false),
        unread: signal(0),
        reader: crate::reminders::Reader::new(saved.y.0),
        revealed_request: stored(String::new()),
        jump_ready: signal(false),
    };
    let draft = document(ui, key, Draft::card(&card));
    effect(move || {
        let target = ui.card_event.get();
        let source_card = ui.card_id();
        if target.is_none() {
            return;
        }
        reading.jump_ready.set(false);
        ui.spawn(async move {
            // Markdown measures asynchronously; reveal the Timeline after initial layout,
            // then its actual row bounds refine the requested message position.
            next_frame().await;
            next_frame().await;
            if reading.jump_ready.try_get().is_some()
                && ui.card_event.get_untracked() == target
                && ui.page.get_untracked() == "card"
                && ui.card.get_untracked() == source_card
            {
                reading.jump_ready.set(true);
                reading.scroll.scroll_to_end(false);
            }
        });
    });
    effect(move || {
        let _ = ui.reminders.get();
        let _ = crate::reminders::foreground();
        let page = ui.page.get();
        let _ = ui.files.sidebar_open.get();
        let _ = ui.narrow.get();
        let _ = ui.overlays.quick_open.get();
        let _ = ui.utility_bar.popup.get();
        let _ = ui.overlays.native_modal.get();
        let active_destination = if is_embedded {
            ui.files.sidebar_open.get()
                && ui.files.workbench_tab.get() == crate::files::sidebar::WorkbenchTab::Board
        } else {
            matches!(page.as_str(), "card" | "review")
                && untracked(|| ui.card_id()) == ui.card.get_untracked()
        };
        if active_destination {
            reading.reader.check(ui);
        }
    });
    let mark_read_card = card.id.clone();
    let last_marked_read = stored(0u64);
    effect(move || {
        let page = ui.page.get();
        let active_card = ui.card.get();
        let review_drawer_open = ui.review_state.card_drawer_open.get();
        let fg = crate::reminders::foreground();
        let blocked = ui.has_blocking_overlay_tracked();
        let latest_seq = ui.index.with(|idx| {
            idx.last_event_by_card
                .get(&mark_read_card)
                .copied()
                .unwrap_or(0)
        });
        let timeline_seq = ui.card_timelines.with(|timelines| {
            timelines
                .get(&mark_read_card)
                .and_then(|st| st.events.iter().map(|e| e.sequence).max())
                .unwrap_or(0)
        });
        let target_seq = latest_seq.max(timeline_seq);
        let card_visible = page == "card"
            || (page == "review" && review_drawer_open)
            || (is_embedded
                && ui.files.sidebar_open.get()
                && ui.files.workbench_tab.get() == crate::files::sidebar::WorkbenchTab::Board);
        if !fg
            || blocked
            || !card_visible
            || (!is_embedded && active_card != mark_read_card)
            || target_seq == 0
        {
            return;
        }
        let already_read = ui
            .snapshot
            .with(|s| canban_notifications::read_sequence(s, &mark_read_card));
        if target_seq <= already_read || target_seq <= last_marked_read.get() {
            return;
        }
        let prev_marked = last_marked_read.get();
        last_marked_read.replace(target_seq);
        let cid = mark_read_card.clone();
        if !ui.has_rpc_dispatcher() {
            ui.snapshot.update(|s| {
                let project_id = s
                    .cards
                    .iter()
                    .find(|c| c.id == cid)
                    .map(|c| c.project_id.clone())
                    .unwrap_or_default();
                if let Some(old) = s.card_reads.iter_mut().find(|r| r.card_id == cid) {
                    old.sequence = old.sequence.max(target_seq);
                } else {
                    s.card_reads.push(canban_types::CardRead {
                        id: cid.clone(),
                        project_id,
                        card_id: cid,
                        sequence: target_seq,
                    });
                }
            });
            return;
        }
        let project_id = ui.snapshot.with_untracked(|s| {
            s.cards
                .iter()
                .find(|c| c.id == cid)
                .map(|c| c.project_id.clone())
                .unwrap_or_default()
        });
        let guard = ui.begin_in_flight_guard(
            cid.clone(),
            crate::presenter::submission::InFlightMutationKind::NotificationsRead {
                project_id,
                sequence: target_seq,
            },
        );
        ui.spawn(async move {
            let result = ui
                .call_routed_async(
                    "notifications.read",
                    serde_json::json!({ "card_id": cid, "sequence": target_seq }),
                    None,
                )
                .await;
            if let Ok(value) = result
                && let Ok(read) = serde_json::from_value::<canban_types::CardRead>(value)
            {
                ui.record_card_reads(&[read]);
                guard.finish(true, None);
            } else {
                guard.finish(false, None);
                let _ = last_marked_read.try_with(|v| {
                    if *v == target_seq {
                        *v = prev_marked;
                    }
                });
            }
        });
    });
    let viewport_height = stored(0f32);
    let reminder_card = card.id.clone();
    let unread_updates = computed(move || {
        ui.reminder_counts
            .with(|all| all.get(&reminder_card).map(|n| n.unread).unwrap_or(0))
    });
    effect(move || {
        if let Some(card) = ui.current_card() {
            let mut value = draft.get_untracked();
            value.reconcile(Draft::card(&card));
            if value != draft.get_untracked() {
                draft.set(value);
            }
        }
    });
    let last_event = stored(
        ui.index
            .with_untracked(|idx| idx.last_event_by_card.get(&id).copied().unwrap_or(0)),
    );
    let event_card = card.id.clone();
    effect(move || {
        let last = ui.index.with(|idx| {
            idx.last_event_by_card
                .get(&event_card)
                .copied()
                .unwrap_or(0)
        });
        let before = last_event.replace(last);
        if last > before && !reading.follow.get_untracked() {
            reading.unread.update(|n| *n += 1);
        }
    });
    let live_watch_card = card.id.clone();
    effect(move || {
        let live = crate::terminals::card_live_entries_for_ui(ui, &live_watch_card);
        if !live.is_empty()
            && ui.page.get_untracked() == "card"
            && ui.card.get_untracked() == live_watch_card
            && ui.card_tab.get_untracked().is_empty()
        {
            let recent = ui
                .terminal_recent
                .with(|m| m.get(&live_watch_card).cloned());
            if let Some(first) = untracked(|| {
                crate::terminals::default_card_terminal_for_ui(
                    ui,
                    &live_watch_card,
                    recent.as_deref(),
                )
            }) {
                crate::terminals::select_card_tab(ui, &live_watch_card, first);
            }
        }
    });
    let header_el = match embedded {
        Some(emb) => {
            header::render_compact(ui, draft, reading, emb.on_back, emb.on_expand).into_element()
        }
        None => header::render(ui, draft, reading).into_element(),
    };
    let reader_column = {
        view()
            .on_touch(move |event: &TouchEvent| {
                if !is_embedded
                    && event.phase == TouchPhase::Start
                    && ui.files.sidebar_focused.get_untracked()
                {
                    ui.files.sidebar_focused.set(false);
                }
            })
            .flex_1()
            .w_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden()
            .bg(BACKGROUND)
            .child(header_el)
            .child(
                view()
                    .flex_1()
                    .w_full()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .overflow_hidden()
                    .child(
                        scroll()
                            .flex_1()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .element_ref(&reading.scroll)
                            .content_offset(saved)
                            .on_layout(move |b: &Bounds<Points>| {
                                reading.reader.height(ui, b.size.height.0)
                            })
                            .on_scroll(move |e: &ScrollEvent| {
                                reading.reader.viewport(ui, e.offset.y.0, e.size.height.0);
                                capture_scroll(ui, scroll_key.clone(), e);
                                let before = viewport_height.replace(e.size.height.0);
                                if before > 0.
                                    && (before - e.size.height.0).abs() > 0.5
                                    && reading.follow.get_untracked()
                                {
                                    reading.latest();
                                    return;
                                }
                                let bottom =
                                    e.content_size.height.0 - e.offset.y.0 - e.size.height.0 <= 48.;
                                reading.follow.set(bottom);
                                if bottom {
                                    reading.unread.set(0);
                                }
                            })
                            .child(
                                view()
                                    .element_ref(&reading.content)
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .max_w(px(820.))
                                    .self_center()
                                    .px_6()
                                    .py_4()
                                    .gap_3()
                                    .on_layout(move |_: &Bounds<Points>| {
                                        if reading.follow.get_untracked()
                                            && !draft.with_untracked(|d| d.editing)
                                            && ui.overlays.editing_comment.get_untracked().is_none()
                                            && ui
                                                .overlays
                                                .deleting_comment
                                                .get_untracked()
                                                .is_none()
                                        {
                                            reading.scroll.scroll_to_end(false);
                                        }
                                    })
                                    .child(review_draft_banner(ui))
                                    .child(task::render(ui, draft, reading))
                                    .child(details::render(ui, draft))
                                    .child(when(
                                        move || draft.with(|d| d.workspace_details),
                                        move || {
                                            view()
                                                .gap_2()
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .items_center()
                                                        .justify_between()
                                                        .child(label("Workspace"))
                                                        .child(chrome_button(
                                                            Icon::Close,
                                                            "Hide workspace details",
                                                            move |_| {
                                                                draft.update(|d| {
                                                                    d.workspace_details = false
                                                                })
                                                            },
                                                        )),
                                                )
                                                .child(crate::components::git_workspace::panel(ui))
                                        },
                                    ))
                                    .child(timeline::render(ui, reading)),
                            ),
                    )
                    .child(when(
                        move || reading.unread.get() > 0 || unread_updates.get() > 0,
                        move || {
                            compact_action(
                                move || {
                                    if unread_updates.get() > 0 {
                                        format!("{} unread ↓", unread_updates.get())
                                    } else {
                                        format!("{} new ↓", reading.unread.get())
                                    }
                                },
                                Variant::Quiet,
                                move |_| reading.latest(),
                            )
                            .self_center()
                        },
                    ))
                    .child(workflow::render(ui)),
            )
    };

    reader_column.into_element()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn title_proxy(draft: Signal<Draft>) -> Signal<String> {
    let text = signal(draft.get_untracked().title);
    effect(move || {
        let value = text.get();
        if value != draft.get_untracked().title {
            draft.update(|d| d.title = value);
        }
    });
    effect(move || {
        let value = draft.get().title;
        if text.get_untracked() != value {
            text.set(value);
        }
    });
    text
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn proxy(draft: Signal<Draft>, comment: bool) -> Signal<String> {
    let text = signal(if comment {
        draft.get_untracked().comment
    } else {
        draft.get_untracked().body
    });
    effect(move || {
        let value = text.get();
        if comment {
            if value != draft.get_untracked().comment {
                draft.update(|d| d.comment = value);
            }
        } else if value != draft.get_untracked().body {
            draft.update(|d| d.body = value);
        }
    });
    effect(move || {
        let value = if comment {
            draft.get().comment
        } else {
            draft.get().body
        };
        if text.get_untracked() != value {
            text.set(value);
        }
    });
    text
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, PartialEq, Eq)]
struct ReviewDraftBannerModel {
    card_id: String,
    author: String,
    head_note: String,
    summary_preview: String,
    files_summary: String,
}

/// Local unpublished PR review draft banner on the Card detail view.
#[cfg(not(target_arch = "wasm32"))]
fn review_draft_banner(ui: Ui) -> impl IntoElement {
    let model = computed(move || {
        let card = ui.current_card()?;
        let draft = ui.index.with(|idx| idx.review_draft(&card.id).cloned())?;
        let author = draft.author.as_deref().unwrap_or("Agent").to_owned();
        let head_note = draft
            .compare_sha
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| format!(" · head {}", &s[..s.len().min(7)]))
            .unwrap_or_default();
        let count = draft.comments.len();
        let mut files = Vec::<String>::new();
        for c in &draft.comments {
            let short = c.path.rsplit('/').next().unwrap_or(&c.path).to_owned();
            if !files.contains(&short) {
                files.push(short);
            }
        }
        let files_summary = if count == 0 {
            "Summary only (0 inline comments)".to_owned()
        } else {
            let shown: Vec<String> = files.iter().take(3).cloned().collect();
            let more = if files.len() > 3 {
                format!(" +{} more", files.len() - 3)
            } else {
                String::new()
            };
            format!(
                "{count} inline comment{} across {}{more}",
                if count == 1 { "" } else { "s" },
                shown.join(", ")
            )
        };
        let summary_preview = draft
            .summary
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_owned();
        Some(ReviewDraftBannerModel {
            card_id: card.id,
            author,
            head_note,
            summary_preview,
            files_summary,
        })
    });
    dynamic(move || {
        let Some(m) = model.get() else {
            return view().into_element();
        };
        let cid_discard = m.card_id.clone();
        let cid_open = m.card_id;
        let mut box_view = view()
            .w_full()
            .pl_3()
            .pr_2p5()
            .py_2p5()
            .border_l(px(2.))
            .border_color(ACCENT)
            .bg(INSET)
            .gap_1p5()
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(icon_tinted(Icon::Eye, ACCENT).w(px(14.)).h(px(14.)))
                            .child(
                                label(format!(
                                    "{} · local PR review draft{}",
                                    m.author, m.head_note
                                ))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(12.5)),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                compact_action("Discard", Variant::Quiet, move |_| {
                                    crate::review::discard_review_draft(ui, &cid_discard);
                                })
                                .disabled(move || ui.is_method_pending("review.draft.clear")),
                            )
                            .child(compact_action(
                                "Open in PR Diff & Publish →",
                                Variant::Primary,
                                move |_| crate::review::open_card_pr(ui, &cid_open),
                            )),
                    ),
            );
        if !m.summary_preview.is_empty() {
            box_view = box_view.child(muted(m.summary_preview).truncate());
        }
        view()
            .w_full()
            .border_b_1()
            .border_color(BORDER)
            .child(box_view.child(muted(m.files_summary).text_size(px(11.5))))
            .into_element()
    })
}

/// Open this Card's conversation thread in Chats, resolving any host-qualified
/// thread ID from the current snapshot before falling back to the host-scoped
/// `thread:card:<id>` (or `host::<host>::thread:card:<raw_id>` for remote cards).
pub(super) fn open_conversation(ui: Ui, card_id: &str) {
    let raw_tid =
        canban_types::resource_thread_id("card", canban_types::unqualified_entity_id(card_id));
    let thread_id = ui.snapshot.with_untracked(|s| {
        let host = s.card_host(card_id);
        let fallback = if !host.is_empty() && host != "local" {
            canban_types::qualify_host_id(host, &raw_tid)
        } else {
            raw_tid
        };
        s.chat_threads
            .iter()
            .find(|t| {
                s.host_of(&t.id) == host
                    && (t.id == fallback
                        || (t.owner.owner_kind() == "card" && t.owner.owner_id() == card_id))
            })
            .map(|t| t.id.clone())
            .unwrap_or(fallback)
    });
    #[cfg(not(target_arch = "wasm32"))]
    let target_ui = ui.focused_pane();
    #[cfg(target_arch = "wasm32")]
    let target_ui = ui;
    crate::chats::state::open_thread(target_ui, thread_id);
}

/// Task previews, comments and references share one product reader.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn markdown(ui: Ui, body: impl Fn() -> String + 'static) -> nsh_base::TextViewElement {
    crate::editor::reader(ui, body)
}
