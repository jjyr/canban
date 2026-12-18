//! Pushed mobile Card workspace: `Conversation | Diff | Shell` controlled by top
//! `SegmentedControl`, reusing the shared Conversation thread & composer from `mobile/chats.rs`
//! alongside Task workflow retry/review banners, Edit Card sheet, and Rework sheet.
#[cfg(not(target_arch = "wasm32"))]
use super::chrome::empty_state;
#[cfg(not(target_arch = "wasm32"))]
use super::terminals;
use super::{
    CardSegment, MobileSheet, MobileState,
    chrome::{
        MOBILE_BODY, hairline_divider, ios_header_reconnect_item, is_ios, mobile_body,
        mobile_button, mobile_field, mobile_footnote, mobile_header_reconnect_indicator,
        mobile_inline_button, mobile_segmented_control, mobile_subhead, mobile_title,
        section_header, surface_block, trigger_haptic,
    },
    diff,
};
use crate::presenter::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_terminal::TerminalView;
use canban_types::Card;
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{
    Haptic,
    element::{desktop::MenuItem, header::HeaderItem},
    prelude::*,
};
use serde_json::json;

#[derive(Clone, PartialEq)]
enum WorkflowRetryKind {
    Deliver,
    Agent(String),
}

fn is_global_project(project_id: &str) -> bool {
    let bare = canban_types::unqualified_entity_id(project_id.trim());
    canban_types::is_global_project_id(bare) || bare == "__global__"
}

#[derive(Clone, PartialEq)]
struct CardHeaderModel {
    id: String,
    number: u64,
    title: String,
    stage: String,
    project_id: String,
    project_name: String,
    has_repo: bool,
    host_id: String,
    host_offline: bool,
    body: String,
    branch: Option<String>,
    revision: u64,
    sync_mark: Option<canban_types::SyncMark>,
    human_reason: Option<String>,
    approval_run: Option<(String, u32, bool)>, // (run_id, visit, is_deliver)
    retry_info: Option<(WorkflowRetryKind, String)>,
    stages: Vec<(String, String)>,
    assignee: Option<String>,
    assignee_icon: Option<Icon>,
    active: bool,
    profiles: Vec<(String, Icon)>,
}

fn build_card_model(ui: Ui, card_id: &str) -> Option<CardHeaderModel> {
    let all_targets = ui.mention_targets();
    let profiles: Vec<(String, Icon)> = all_targets
        .iter()
        .filter(|p| p.enabled)
        .map(|p| (p.id.clone(), crate::runtimes::provider(p).0))
        .collect();
    ui.snapshot.with(|s| {
        let card: &Card = s.cards.iter().find(|c| c.id == card_id)?;
        let host_id = s.card_host(&card.id).to_owned();
        let host_offline = s.is_host_offline(&host_id);
        let sync_mark = s.pending_sync.get(&card.id).cloned();
        let human_reason = card
            .human_gate
            .as_ref()
            .map(|g| g.reason.clone())
            .or_else(|| card.attention.clone())
            .filter(|r| !r.trim().is_empty());
        let approval_run = s
            .workflow_runs
            .iter()
            .find(|r| {
                r.active()
                    && r.card_id.as_deref() == Some(card.id.as_str())
                    && matches!(r.state.as_str(), "waiting_approval" | "stale")
            })
            .map(|r| {
                let is_deliver = r.step.as_ref().is_some_and(|k| {
                    matches!(
                        r.definition.steps.get(k),
                        Some(canban_types::WorkflowStep::Deliver { .. })
                    )
                });
                (r.id.clone(), r.visit, is_deliver)
            });

        // Detect stuck/failed workflow or replaced-core agent eligible for Retry.
        let mut retry_info: Option<(WorkflowRetryKind, String)> = None;
        for run in s
            .workflow_runs
            .iter()
            .filter(|r| r.active() && r.card_id.as_deref() == Some(card.id.as_str()))
        {
            let is_deliver_step = run.step.as_ref().is_some_and(|k| {
                matches!(
                    run.definition.steps.get(k),
                    Some(canban_types::WorkflowStep::Deliver { .. })
                )
            });
            let active_agent = run.terminal_id.as_deref().and_then(|tid| {
                s.terminals.iter().find(|t| t.id == tid).and_then(|t| {
                    let a = t.agent.as_ref()?;
                    let core_replaced = a.connection_state == "replaced";
                    let stopped = core_replaced
                        || a.terminal.is_none()
                        || a.observed.as_ref().is_some_and(|v| {
                            matches!(v["state"].as_str(), Some("finished" | "missing"))
                        });
                    let retryable = stopped
                        && (core_replaced
                            || matches!(
                                a.state.as_str(),
                                "failed" | "blocked" | "needs_report" | "missing" | "unknown"
                            ));
                    let err = a
                        .error
                        .clone()
                        .or_else(|| core_replaced.then(|| "Runtime restarted".to_owned()));
                    Some((tid.to_owned(), retryable, err))
                })
            });
            let agent_retryable = active_agent.as_ref().is_some_and(|(_, r, _)| *r);
            if is_deliver_step
                && (run.state == "waiting_delivery"
                    || (run.state == "running" && (run.error.is_some() || agent_retryable)))
            {
                let msg = run
                    .error
                    .clone()
                    .or_else(|| active_agent.as_ref().and_then(|(_, _, e)| e.clone()))
                    .unwrap_or_else(|| "Delivery paused".to_owned());
                retry_info = Some((WorkflowRetryKind::Deliver, msg));
                break;
            }
            if !is_deliver_step
                && agent_retryable
                && let Some((tid, _, err)) = active_agent
            {
                let msg = err
                    .or_else(|| run.error.clone())
                    .unwrap_or_else(|| "Agent stopped".to_owned());
                retry_info = Some((WorkflowRetryKind::Agent(tid), msg));
                break;
            }
        }

        let is_global = is_global_project(&card.project_id);
        let project = s.projects.iter().find(|p| p.id == card.project_id);
        let project_name = if is_global {
            "General".to_owned()
        } else {
            project
                .map(|p| p.name.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "General".to_owned())
        };
        let has_repo = !is_global && project.is_some_and(|p| !p.directory.trim().is_empty());
        let mut stages: Vec<(String, String)> = project
            .map(|p| {
                p.workflow
                    .stages
                    .iter()
                    .map(|st| (st.id.clone(), st.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if stages.is_empty() && is_global {
            stages = vec![
                ("backlog".to_owned(), "Backlog".to_owned()),
                ("develop".to_owned(), "Develop".to_owned()),
                ("review".to_owned(), "Review".to_owned()),
                ("done".to_owned(), "Done".to_owned()),
            ];
        }
        let assignee_icon = card.assignee.as_deref().map(|aid| {
            all_targets
                .iter()
                .find(|p| p.id == aid)
                .map(|p| crate::runtimes::provider(p).0)
                .unwrap_or_else(|| crate::runtimes::agent_icon(aid))
        });
        Some(CardHeaderModel {
            id: card.id.clone(),
            number: card.number,
            title: card.title.clone(),
            stage: card.stage.clone(),
            project_id: card.project_id.clone(),
            project_name,
            has_repo,
            host_id,
            host_offline,
            body: card.body.clone(),
            branch: if has_repo {
                card.branch.clone().filter(|b| !b.is_empty())
            } else {
                None
            },
            revision: card.revision,
            sync_mark,
            human_reason,
            approval_run,
            retry_info,
            stages,
            assignee: card.assignee.clone(),
            assignee_icon,
            active: card.active(),
            profiles,
        })
    })
}

fn deliver_card(ui: Ui, card_id: &str, rev: u64, has_deliver_run: bool) {
    trigger_haptic(Haptic::Selection);
    if !crate::backend::is_connected() {
        ui.notify("Delivered");
        return;
    }
    if has_deliver_run {
        dispatch_complete_concurrent(
            ui,
            "workflow.deliver",
            json!({"card_id": card_id, "revision": rev}),
            |_| {},
        );
    } else if let Some(card) = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card_id).cloned())
    {
        crate::card::quick_merge_start(ui, card);
    }
}

fn conversation_view(
    ui: Ui,
    state: MobileState,
    card_id: String,
    model: Memo<Option<CardHeaderModel>>,
) -> impl IntoElement {
    let thread_id = ui
        .snapshot
        .with_untracked(|s| crate::chats::state::resolve_card_thread_id(s, &card_id));
    let user_toggled_details = signal(Option::<bool>::None);
    #[cfg(target_arch = "wasm32")]
    let body_hydrated = {
        let body_sig = signal(false);
        let body_timer = set_timeout(std::time::Duration::from_millis(50), move || {
            let _ = body_sig.try_set(true);
        });
        cleanup(move || drop(body_timer));
        body_sig
    };
    #[cfg(not(target_arch = "wasm32"))]
    let body_hydrated = signal(true);

    let details_open = computed(move || {
        user_toggled_details
            .get()
            .unwrap_or_else(|| model.get().is_some_and(|m| !m.body.trim().is_empty()))
    });

    let task_context_slot = dynamic(move || {
        let Some(m) = model.get() else {
            return mobile_subhead("Card not found").into_element();
        };
        let mut col = view().w_full().gap_4();

        if let Some((retry_kind, err_msg)) = m.retry_info.clone() {
            let cid_retry = m.id.clone();
            let rev_retry = m.revision;
            let btn_lbl = match &retry_kind {
                WorkflowRetryKind::Deliver => "Retry auto-merge",
                WorkflowRetryKind::Agent(_) => "Retry",
            };
            col = col.child(
                surface_block()
                    .bg(DANGER_SURFACE)
                    .flex_row()
                    .items_stretch()
                    .child(view().w(px(3.)).bg(DANGER).flex_shrink_0())
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .p_3p5()
                            .gap_2()
                            .child(
                                text("Workflow paused")
                                    .text_size(px(14.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(DANGER),
                            )
                            .child(mobile_body(err_msg))
                            .child(mobile_inline_button(btn_lbl, Variant::Primary, move |_| {
                                if !crate::backend::is_connected() {
                                    ui.notify("Retrying workflow");
                                    return;
                                }
                                match &retry_kind {
                                    WorkflowRetryKind::Deliver => {
                                        dispatch_complete_concurrent(
                                            ui,
                                            "workflow.deliver",
                                            json!({
                                                "card_id": cid_retry,
                                                "revision": rev_retry,
                                            }),
                                            |_| {},
                                        );
                                    }
                                    WorkflowRetryKind::Agent(tid) => {
                                        dispatch_complete_concurrent(
                                            ui,
                                            "execution.retry",
                                            json!({ "terminal_id": tid }),
                                            |_| {},
                                        );
                                    }
                                }
                            })),
                    ),
            );
        }

        if let Some(reason) = m.human_reason {
            let cid_rework = m.id.clone();
            let cid_deliver = m.id.clone();
            let run = m.approval_run.clone();
            let rev = m.revision;
            let mut bar = view().w_full().flex_row().gap_2();
            bar = bar.child(
                mobile_inline_button("Rework", Variant::Secondary, move |_| {
                    state.open_sheet(MobileSheet::Rework(cid_rework.clone()));
                })
                .flex_1(),
            );
            if let Some((run_id, visit, is_deliver)) = run {
                bar = bar.child(
                    mobile_inline_button(
                        if is_deliver { "Deliver" } else { "Approve" },
                        Variant::Primary,
                        move |_| {
                            if !crate::backend::is_connected() {
                                ui.notify("Approved");
                                return;
                            }
                            if is_deliver {
                                deliver_card(ui, &cid_deliver, rev, true);
                            } else {
                                dispatch_complete_concurrent(
                                    ui,
                                    "workflow.decide",
                                    json!({
                                        "run_id": run_id,
                                        "visit": visit,
                                        "revision": rev,
                                        "decision": "approve",
                                    }),
                                    |_| {},
                                );
                            }
                        },
                    )
                    .flex_1(),
                );
            }
            col = col.child(
                surface_block()
                    .bg(ATTENTION_SURFACE)
                    .flex_row()
                    .items_stretch()
                    .child(view().w(px(3.)).bg(ATTENTION).flex_shrink_0())
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .p_3p5()
                            .gap_2p5()
                            .child(
                                text("Needs review")
                                    .text_size(px(14.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ATTENTION),
                            )
                            .child(mobile_body(reason))
                            .child(bar),
                    ),
            );
        }

        let sync_chip = m.sync_mark.map(|mark| {
            let (lbl, tone) = crate::hosts::sync_chip_spec(mark);
            status(lbl, tone)
        });
        let assignee_chip = m.assignee.as_ref().map(|a| {
            let ic = m
                .assignee_icon
                .unwrap_or_else(|| crate::runtimes::agent_icon(a));
            let (bg, fg) = tone_colors(Tone::Neutral);
            view()
                .px_2()
                .py_0p5()
                .rounded_full()
                .bg(bg)
                .flex_row()
                .items_center()
                .gap_1()
                .child(icon_tinted(ic, fg).w(px(12.)).h(px(12.)).flex_shrink_0())
                .child(
                    text(format!("@{a}"))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg),
                )
        });
        let context_body = m.body.clone();
        let has_body = !context_body.trim().is_empty();
        let branch_label = m.branch.clone();
        let stage_label = m
            .stages
            .iter()
            .find(|(sid, _)| sid == &m.stage)
            .map(|(_, sname)| sname.clone())
            .unwrap_or_else(|| m.stage.clone());

        let mut ctx = view().w_full().gap_2p5().child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .child(status(stage_label, Tone::Info))
                        .child(status(m.project_name.clone(), Tone::Neutral))
                        .children(assignee_chip)
                        .children(sync_chip)
                        .children(
                            branch_label
                                .map(|b| mobile_footnote(b).font_family(MONO_FONT).truncate()),
                        ),
                )
                .children(has_body.then(|| {
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .px_2p5()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.65).scale(0.96))
                        .child(
                            text(move || {
                                if details_open.get() {
                                    "Hide"
                                } else {
                                    "Details"
                                }
                            })
                            .text_size(px(14.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(MUTED),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            let next = !details_open.get_untracked();
                            user_toggled_details.set(Some(next));
                        })
                })),
        );
        if has_body {
            ctx = ctx.child(when(
                move || details_open.get() && body_hydrated.get(),
                move || {
                    let body_md = context_body.clone();
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .p_3p5()
                        .rounded(px(10.))
                        .bg(SURFACE)
                        .child(
                            canban_ui_kit::markdown::reader(move || body_md.clone())
                                .text_size(px(MOBILE_BODY))
                                .on_link_press(move |e: &nsh_base::TextViewLinkPressEvent| {
                                    crate::links::open(ui, &e.url);
                                }),
                        )
                },
            ));
        }
        ctx = ctx.child(hairline_divider());
        col = col.child(ctx);
        col.into_element()
    })
    .into_element();

    super::chats::embedded_thread_view(ui, state, thread_id, Some(task_context_slot))
}

#[cfg(not(target_arch = "wasm32"))]
fn card_terminal_view(
    ui: Ui,
    state: MobileState,
    card_id: String,
    model: Memo<Option<CardHeaderModel>>,
    is_visible: impl Fn() -> bool + Copy + 'static,
) -> impl IntoElement {
    let entries_memo = computed({
        let cid = card_id.clone();
        move || crate::terminals::card_live_entries_for_ui(ui, &cid)
    });
    let host_offline = computed(move || model.get().is_some_and(|m| m.host_offline));
    let selected_tid = signal(String::new());

    let active_entry = computed(move || {
        let rows = entries_memo.get();
        let chosen = selected_tid.get();
        if !chosen.is_empty()
            && let Some(found) = rows.iter().find(|e| e.saved.id == chosen)
        {
            return Some(found.clone());
        }
        rows.first().cloned()
    });
    let active_id = computed(move || {
        active_entry.with(|entry| entry.as_ref().map(|entry| entry.saved.id.clone()))
    });

    let cid_bar = card_id.clone();
    view()
        .flex_1()
        .flex_col()
        .min_h(px(0.))
        .child(when(
            move || !entries_memo.with(Vec::is_empty),
            move || {
                let cid_new_bar = cid_bar.clone();
                view()
                    .w_full()
                    .flex_shrink_0()
                    .h(px(46.))
                    .px_4()
                    .border_b_1()
                    .border_color(BORDER)
                    .bg(BACKGROUND)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        scroll()
                            .horizontal()
                            .scrollbar(false)
                            .flex_1()
                            .min_w(px(0.))
                            .child(dynamic(move || {
                                let rows = entries_memo.get();
                                let active_id =
                                    active_entry.get().map(|e| e.saved.id).unwrap_or_default();
                                view().flex_row().items_center().gap_1p5().children(
                                    rows.into_iter().map(|entry| {
                                        let eid = entry.saved.id.clone();
                                        let eid_press = eid.clone();
                                        let is_sel = eid == active_id;
                                        press_target()
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .px_3()
                                            .rounded_full()
                                            .bg(if is_sel { ACCENT_FILL } else { SURFACE })
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                text(entry.title())
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if is_sel {
                                                        ON_ACCENT
                                                    } else {
                                                        TEXT
                                                    }),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                selected_tid.set(eid_press.clone());
                                            })
                                    }),
                                )
                            })),
                    )
                    .child(
                        press_target()
                            .min_h(px(44.))
                            .min_w(px(44.))
                            .px_3()
                            .rounded_full()
                            .bg(SURFACE)
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .active(|s| s.opacity(0.65))
                            .child(icon_tinted(Icon::Plus, ACCENT).w(px(13.)).h(px(13.)))
                            .child(
                                text("Shell")
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ACCENT),
                            )
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                if let Some(m) = model.get_untracked() {
                                    crate::terminals::create_in_card(
                                        ui,
                                        m.project_id,
                                        cid_new_bar.clone(),
                                        false,
                                    );
                                }
                            }),
                    )
            },
        ))
        .child(when(
            move || is_visible() && active_id.with(Option::is_none),
            move || {
                let cid_new = card_id.clone();
                view().flex_1().justify_center().child(empty_state(
                    Icon::Terminal,
                    Tone::Neutral,
                    "No active terminal",
                    "",
                    Some(
                        mobile_button("Start Shell", Variant::Primary, move |_| {
                            if let Some(m) = model.get_untracked() {
                                crate::terminals::create_in_card(
                                    ui,
                                    m.project_id,
                                    cid_new.clone(),
                                    false,
                                );
                            }
                        })
                        .into_element(),
                    ),
                ))
            },
        ))
        .child(each(
            move || {
                if is_visible() {
                    active_id.get().into_iter().collect::<Vec<_>>()
                } else {
                    Vec::new()
                }
            },
            String::clone,
            move |entry_id, _| {
                let focus_req = move || canban_terminal::FocusRequest {
                    ticket: 0,
                    enabled: state.sheet.with(Option::is_none) && is_visible(),
                };
                let offline_msg = move || {
                    if host_offline.get() {
                        "Terminal needs a connection".to_owned()
                    } else {
                        String::new()
                    }
                };

                let mounted_id = entry_id.get_untracked();
                let entry = computed(move || {
                    active_entry
                        .get()
                        .filter(|entry| entry.saved.id == mounted_id)
                });
                let term_view = if crate::backend::is_connected() {
                    terminals::live_terminal(ui, entry, host_offline, focus_req)
                } else {
                    let title = entry.with_untracked(|entry| {
                        entry
                            .as_ref()
                            .map(crate::terminals::Entry::title)
                            .unwrap_or_default()
                    });
                    TerminalView::preview(
                        format!(
                            concat!(
                                "\x1b[1;36m{}\x1b[0m · Mobile Terminal\r\n",
                                "$ cargo nextest run --workspace\r\n",
                                "running 931 tests... ok\r\n> ",
                            ),
                            title,
                        ),
                        crate::utilities::terminal_theme,
                        move || crate::utilities::terminal_font(ui),
                        focus_req,
                    )
                };

                term_view
                    .mobile_controls(true)
                    .offline_notice(offline_msg)
                    .on_fullscreen_toggle(move || {
                        state.terminal_fullscreen.update(|f| *f = !*f);
                    })
                    .into_element()
            },
        ))
}

pub(crate) fn pushed_page(
    ui: Ui,
    state: MobileState,
    card_id: String,
    initial_segment: CardSegment,
) -> impl IntoElement {
    crate::links::set_mobile_card_opener(ui, move |cid| {
        state.push_card(cid, CardSegment::Conversation);
    });
    // This signal belongs to the pushed route, which can outlive the row that opened it.
    #[cfg(target_arch = "wasm32")]
    let initial_segment = if initial_segment == CardSegment::Shell {
        CardSegment::Conversation
    } else {
        initial_segment
    };
    let segment_sig = signal(initial_segment);
    #[cfg(target_arch = "wasm32")]
    {
        let cid_tl = card_id.clone();
        let tl_fetch_timer = set_timeout(std::time::Duration::from_millis(80), move || {
            ui.ensure_card_timeline(cid_tl.clone());
        });
        cleanup(move || {
            drop(tl_fetch_timer);
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    ui.ensure_card_timeline(card_id.clone());

    let cid_model = card_id.clone();
    let model = computed(move || build_card_model(ui, &cid_model));

    let cid_actions = card_id.clone();
    let cid_conv = card_id.clone();
    let cid_term = card_id.clone();
    let cid_diff = card_id.clone();

    let title_fn = move || {
        model
            .get()
            .map(|m| format!("#{} {}", m.number, m.title))
            .unwrap_or_else(|| "Card".to_owned())
    };

    let more_menu = {
        let cid_m = cid_actions.clone();
        move || {
            let Some(m) = model.get_untracked() else {
                return Vec::new();
            };
            let cid_edit = cid_m.clone();
            let cid_rework = cid_m.clone();
            let cid_deliv = cid_m.clone();
            let rev = m.revision;
            let has_run = m.approval_run.is_some();

            let stage_items: Vec<MenuItem> = m
                .stages
                .iter()
                .map(|(sid, sname)| {
                    let cid_move = cid_m.clone();
                    let sid_target = sid.clone();
                    MenuItem::new(sname.clone())
                        .checked(sid == &m.stage)
                        .on_select(move || {
                            trigger_haptic(Haptic::Selection);
                            move_card(ui, &cid_move, &sid_target);
                            state.board_stage.set(sid_target.clone());
                        })
                })
                .collect();

            let mut items =
                vec![
                    MenuItem::new("Edit Card")
                        .symbol("pencil")
                        .on_select(move || {
                            trigger_haptic(Haptic::Selection);
                            state.open_sheet(MobileSheet::EditCard(cid_edit.clone()));
                        }),
                ];
            if !stage_items.is_empty() {
                items.push(MenuItem::submenu("Move to…", stage_items).symbol("arrow.right.circle"));
            }
            if m.active && !m.profiles.is_empty() {
                let mut assign_items: Vec<MenuItem> = m
                    .profiles
                    .iter()
                    .map(|(pid, _)| {
                        let cid_assign = cid_m.clone();
                        let assign_pid = pid.clone();
                        MenuItem::new(format!("@{pid}"))
                            .checked(m.assignee.as_deref() == Some(pid.as_str()))
                            .on_select(move || {
                                trigger_haptic(Haptic::Selection);
                                assign_card(ui, &cid_assign, Some(&assign_pid));
                            })
                    })
                    .collect();
                if m.assignee.is_some() {
                    let cid_unassign = cid_m.clone();
                    assign_items.push(MenuItem::separator());
                    assign_items.push(MenuItem::new("Unassign").on_select(move || {
                        trigger_haptic(Haptic::Selection);
                        assign_card(ui, &cid_unassign, None);
                    }));
                }
                items.push(
                    MenuItem::submenu("Assign Agent", assign_items).symbol("person.badge.key"),
                );
            }
            items.push(
                MenuItem::new("Return for rework")
                    .symbol("arrow.uturn.backward")
                    .on_select(move || {
                        state.open_sheet(MobileSheet::Rework(cid_rework.clone()));
                    }),
            );
            if m.has_repo {
                items.push(
                    MenuItem::new("Deliver…")
                        .symbol("paperplane")
                        .on_select(move || {
                            deliver_card(ui, &cid_deliv, rev, has_run);
                        }),
                );
            }
            if let Some(br) = m.branch {
                items.push(MenuItem::separator());
                items.push(MenuItem::new("Copy branch").symbol("doc.on.doc").on_select(
                    move || {
                        copy_text(ui, br.clone());
                    },
                ));
            }
            items
        }
    };

    let move_cid_gallery = cid_actions.clone();
    let desktop_header = view()
        .w_full()
        .h(px(52.))
        .px_3()
        .border_b_1()
        .border_color(BORDER)
        .bg(BACKGROUND)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .min_h(px(44.))
                .min_w(px(44.))
                .px_2()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .active(|s| s.opacity(0.65).scale(0.96))
                .child(icon_tinted(Icon::Back, ACCENT).w(px(18.)).h(px(18.)))
                .child(
                    text("Back")
                        .text_size(px(15.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ACCENT),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    state.pop();
                }),
        )
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .child(mobile_title(title_fn).truncate().min_w(px(0.))),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(mobile_header_reconnect_indicator(ui, state, None))
                .child(
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .w(px(44.))
                        .h(px(44.))
                        .flex_shrink_0()
                        .rounded(px(10.))
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.65).scale(0.94))
                        .accessibility_label(Some(SharedString::from("Card actions")))
                        .child(icon_tinted(Icon::More, MUTED).w(px(18.)).h(px(18.)))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            state.open_sheet(MobileSheet::MoveCard(move_cid_gallery.clone()));
                        }),
                ),
        );

    let mut page = nav_page()
        .key(format!("mobile-card:{card_id}"))
        .title(title_fn)
        .header_large_title(false)
        .header_shadow_visible(false)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .hides_bottom_bar_when_pushed(true)
        .header_visible(move || !state.terminal_fullscreen.get())
        .on_dismiss(move |_: &()| {
            state.terminal_fullscreen.set(false);
            state.pop();
        });

    if is_ios() {
        page = page.header_right_items(move || {
            let mut items = vec![
                HeaderItem::symbol("ellipsis.circle")
                    .key("card-more")
                    .label("Card actions")
                    .menu(more_menu()),
            ];
            if let Some(item) = ios_header_reconnect_item(ui, state, None) {
                items.push(item);
            }
            items
        });
    } else {
        page = page.header(desktop_header);
    }

    let has_repo_sig = computed(move || model.get().is_none_or(|m| m.has_repo));

    let conv_pane = view()
        .absolute()
        .inset_0()
        .size_full()
        .style_when(
            move || has_repo_sig.get() && segment_sig.get() != CardSegment::Conversation,
            |s| s.hidden(),
        )
        .child(conversation_view(ui, state, cid_conv, model));

    let diff_mounted = signal(initial_segment == CardSegment::Diff);
    effect(move || {
        if !diff_mounted.get_untracked() && segment_sig.get() == CardSegment::Diff {
            diff_mounted.set(true);
        }
    });
    let diff_pane = view()
        .absolute()
        .inset_0()
        .size_full()
        .style_when(
            move || !has_repo_sig.get() || segment_sig.get() != CardSegment::Diff,
            |s| s.hidden(),
        )
        .child(when(
            move || diff_mounted.get(),
            move || diff::segment_view(ui, state, cid_diff.clone()),
        ));

    #[cfg(not(target_arch = "wasm32"))]
    let shell_pane = view()
        .absolute()
        .inset_0()
        .size_full()
        .style_when(
            move || !has_repo_sig.get() || segment_sig.get() != CardSegment::Shell,
            |s| s.hidden(),
        )
        .child(card_terminal_view(ui, state, cid_term, model, move || {
            has_repo_sig.get() && segment_sig.get() == CardSegment::Shell
        }));
    #[cfg(target_arch = "wasm32")]
    let _ = cid_term;

    let segment_labels: &[&str] = {
        #[cfg(not(target_arch = "wasm32"))]
        {
            &["Conversation", "Diff", "Shell"]
        }
        #[cfg(target_arch = "wasm32")]
        {
            &["Conversation", "Diff"]
        }
    };

    page.child(
        view()
            .size_full()
            .flex_col()
            .min_h(px(0.))
            .bg(BACKGROUND)
            .child(when(
                move || !state.terminal_fullscreen.get() && has_repo_sig.get(),
                move || {
                    view()
                        .w_full()
                        .flex_shrink_0()
                        .px_4()
                        .py_1()
                        .min_h(px(44.))
                        .bg(BACKGROUND)
                        .child(
                            mobile_segmented_control(
                                segment_labels,
                                move || segment_sig.get().index(),
                                move |idx| {
                                    if let Some(next) = CardSegment::from_index(idx) {
                                        #[cfg(target_arch = "wasm32")]
                                        if next == CardSegment::Shell {
                                            return;
                                        }
                                        segment_sig.set(next);
                                    }
                                },
                            )
                            .min_h(px(44.)),
                        )
                },
            ))
            .child({
                let pane_stack = view()
                    .flex_1()
                    .w_full()
                    .min_h(px(0.))
                    .relative()
                    .child(conv_pane)
                    .child(diff_pane);
                #[cfg(not(target_arch = "wasm32"))]
                let pane_stack = pane_stack.child(shell_pane);
                pane_stack
            }),
    )
}

pub(crate) fn edit_card_sheet_body(
    ui: Ui,
    state: MobileState,
    card_id: String,
) -> impl IntoElement {
    let initial = untracked(|| {
        let draft_key = format!("card:{card_id}");
        let card = ui
            .snapshot
            .with_untracked(|s| s.cards.iter().find(|c| c.id == card_id).cloned())?;
        let draft_override = ui
            .drafts
            .with(|all| all.get(&draft_key).cloned())
            .filter(|d| d.dirty());
        let (init_title, init_body) = match draft_override {
            Some(d) => (d.title, d.body),
            None => (card.title, card.body),
        };
        Some((init_title, init_body, card.revision, card.project_id))
    });
    let Some((init_title, init_body, init_rev, init_project_id)) = initial else {
        return view().child(mobile_subhead("Card unavailable"));
    };

    let title = signal(init_title);
    let body = signal(init_body);
    let cid_disabled = card_id.clone();

    view()
        .w_full()
        .gap_4()
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("TITLE", None))
                .child(mobile_field(title, "Card title")),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("DESCRIPTION", None))
                .child(
                    nsh_base::input()
                        .value(move || body.get())
                        .on_change(move |v: &str| body.set(v.to_owned()))
                        .multiline(true)
                        .placeholder("Details…")
                        .min_h(px(140.))
                        .px_3p5()
                        .py_2p5()
                        .rounded(px(12.))
                        .bg(INSET)
                        .border_1()
                        .border_color(BORDER)
                        .text_size(px(16.))
                        .text_color(TEXT)
                        .focus(|s| s.border_color(ACCENT)),
                ),
        )
        .child(
            mobile_button("Save", Variant::Primary, move |_| {
                let t = title.get_untracked().trim().to_owned();
                if t.is_empty() || ui.is_entity_pending_untracked(&card_id) {
                    return;
                }
                let b = body.get_untracked();
                if !crate::backend::is_connected() {
                    ui.snapshot.update(|s| {
                        if let Some(c) = s.cards.iter_mut().find(|c| c.id == card_id) {
                            c.title = t;
                            c.body = b;
                            c.revision += 1;
                        }
                    });
                    crate::drafts::remove(ui, &format!("card:{card_id}"));
                    state.close_sheet();
                    ui.notify("Saved");
                    return;
                }
                let (rev, prev_title, prev_body) = ui.snapshot.with_untracked(|s| {
                    s.cards
                        .iter()
                        .find(|c| c.id == card_id)
                        .map(|c| (c.revision, c.title.clone(), c.body.clone()))
                        .unwrap_or((init_rev, String::new(), String::new()))
                });
                let op_id = ui.begin_in_flight(
                    card_id.clone(),
                    crate::presenter::submission::InFlightMutationKind::CardUpdate {
                        title: t.clone(),
                        body: b.clone(),
                    },
                );
                state.close_sheet();
                let cid_cb = card_id.clone();
                let pid_cb = init_project_id.clone();
                let t_cb = t.clone();
                let b_cb = b.clone();
                dispatch_complete_concurrent(
                    ui,
                    "card.update",
                    json!({
                        "card_id": card_id,
                        "revision": rev,
                        "title": t,
                        "body": b,
                    }),
                    move |res| match res {
                        Ok(_) => {
                            ui.finish_in_flight(op_id, true, None);
                            crate::drafts::remove(ui, &format!("card:{cid_cb}"));
                            ui.notify("Saved");
                        }
                        Err(err) => {
                            ui.finish_in_flight(
                                op_id,
                                false,
                                Some(format!("Failed to save task: {err}")),
                            );
                            crate::drafts::put(
                                ui,
                                format!("card:{cid_cb}"),
                                crate::drafts::Draft {
                                    project_id: pid_cb,
                                    title: t_cb,
                                    body: b_cb,
                                    base_title: prev_title,
                                    base_body: prev_body,
                                    revision: rev,
                                    editing: true,
                                    error: err,
                                    ..Default::default()
                                },
                            );
                        }
                    },
                );
            })
            .disabled(move || ui.is_entity_pending(&cid_disabled) || title.get().trim().is_empty()),
        )
}

pub(crate) fn rework_sheet_body(ui: Ui, state: MobileState, card_id: String) -> impl IntoElement {
    let feedback = signal(String::new());
    let busy = signal(false);
    let cid_lookup = card_id.clone();

    let target = computed(move || {
        ui.snapshot.with(|s| {
            let card = s.cards.iter().find(|c| c.id == cid_lookup)?;
            let run = s
                .workflow_runs
                .iter()
                .find(|r| {
                    r.active()
                        && r.card_id.as_deref() == Some(cid_lookup.as_str())
                        && matches!(r.state.as_str(), "waiting_approval" | "stale")
                })
                .map(|r| (r.id.clone(), r.visit));
            Some((card.number, card.title.clone(), card.revision, run))
        })
    });

    dynamic(move || {
        let Some((num, title, rev, run_opt)) = target.get() else {
            return mobile_subhead("Card unavailable").into_element();
        };
        let cid_submit = card_id.clone();
        view()
            .w_full()
            .gap_4()
            .child(mobile_title(format!("#{num} {title}")))
            .child(
                nsh_base::input()
                    .value(move || feedback.get())
                    .on_change(move |v: &str| feedback.set(v.to_owned()))
                    .multiline(true)
                    .placeholder("Feedback…")
                    .min_h(px(120.))
                    .px_3p5()
                    .py_2p5()
                    .rounded(px(12.))
                    .bg(INSET)
                    .border_1()
                    .border_color(BORDER)
                    .text_size(px(MOBILE_BODY))
                    .text_color(TEXT)
                    .focus(|s| s.border_color(ACCENT)),
            )
            .child(
                mobile_button(
                    move || if busy.get() { "Submitting…" } else { "Return for Rework" },
                    Variant::Primary,
                    move |_| {
                        if busy.get_untracked() {
                            return;
                        }
                        let note = feedback.get_untracked();
                        if !crate::backend::is_connected() {
                            ui.notify("Returned for rework");
                            state.close_sheet();
                            return;
                        }
                        if let Some((run_id, visit)) = &run_opt {
                            state.close_sheet();
                            dispatch_complete_concurrent(
                                ui,
                                "workflow.decide",
                                json!({
                                    "run_id": run_id,
                                    "visit": visit,
                                    "revision": rev,
                                    "decision": "rework",
                                    "feedback": note,
                                }),
                                move |res| {
                                    let _ = busy.try_set(false);
                                    if let Err(err) = res {
                                        ui.notify_error(format!(
                                            "Failed to return for rework: {err}"
                                        ));
                                    }
                                },
                            );
                        } else if !note.trim().is_empty() {
                            state.close_sheet();
                            dispatch_complete_concurrent(
                                ui,
                                "comment.add",
                                json!({"card_id": cid_submit, "body": format!("Return for rework:\n\n{note}")}),
                                move |res| {
                                    let _ = busy.try_set(false);
                                    if let Err(err) = res {
                                        ui.notify_error(format!("Failed to add comment: {err}"));
                                    }
                                },
                            );
                        } else {
                            state.close_sheet();
                        }
                    },
                )
                .disabled(move || busy.get()),
            )
            .into_element()
    })
}
