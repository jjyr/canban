use super::inline::{
    approval_title_or_default, desktop_live_relative_time_el, desktop_status_indicator,
    hairline_sep, render_approval_action_buttons,
};
use super::model::*;
use super::rpc::*;
use crate::chats::state;
use crate::presenter::Ui;
use canban_types::{PendingAction, SwarmPlanProgress, SwarmPlanStep, SwarmStatus};
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

fn render_roster_approval_row(
    ui: Ui,
    worker_label: Option<String>,
    action_id: String,
    pending_action: Option<PendingAction>,
) -> View {
    let raw_title = approval_title_or_default(pending_action.as_ref());
    let title = crate::tool_display::clean_action_card_title(&raw_title);
    let approval_fields = pending_action
        .as_ref()
        .map(|a| crate::tool_display::extract_approval_fields(&a.payload))
        .unwrap_or_default();
    let body: Option<String> = if approval_fields.is_empty() {
        pending_action.as_ref().and_then(|a| {
            a.payload
                .get("body")
                .or_else(|| a.payload.get("command"))
                .or_else(|| a.payload.get("summary"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !crate::tool_display::is_internal_policy_reason(s))
                .map(str::to_owned)
        })
    } else {
        None
    };

    let mut header = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5();
    if let Some(w_lbl) = worker_label {
        header = header.child(attention_chip_owned(w_lbl));
    }
    header = header.child(
        label(title)
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(TEXT)
            .truncate()
            .flex_1()
            .min_w(px(0.)),
    );

    let mut block = view().w_full().min_w(px(0.)).gap_1().child(header);
    if !approval_fields.is_empty() {
        block = block.child(crate::chats::parts::render_approval_fields_rows(
            crate::chats::parts::ChatDensity::Desktop,
            &approval_fields,
        ));
    } else if let Some(b) = body {
        block = block.child(
            muted(truncate_inline(&b, 180))
                .text_size(px(11.5))
                .select_text(),
        );
    }
    block.child(render_approval_action_buttons(
        ui,
        action_id,
        pending_action.as_ref(),
    ))
}

pub(super) fn attention_chip_owned(label_text: String) -> View {
    view()
        .px_1p5()
        .py(px(1.))
        .rounded(px(RADIUS_SM))
        .bg(ATTENTION_SURFACE)
        .flex_shrink_0()
        .child(
            text(label_text)
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ATTENTION),
        )
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BoardEntryMeta {
    count: u64,
    unread: u64,
    latest_preview: Option<(String, String, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RosterBannerState {
    LoadingOnly,
    ErrorOnly(String),
    ErrorBanner(String),
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProgressSummaryView {
    summary_line: String,
    progress_ratio: Option<(usize, usize)>,
    any_failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlanChecklistView {
    plan_steps: Vec<SwarmPlanStep>,
    plan_progress: Option<SwarmPlanProgress>,
    owner_to_run_id: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
struct RosterApprovalView {
    worker_label: Option<String>,
    action_id: String,
    pending_action: Option<PendingAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkerRowView {
    state: AgentRunVisualState,
    worker_label: String,
    summary_text: String,
    summary_is_error: bool,
}

pub(super) fn render_inspector_roster_tab(ui: Ui, thread_id: &str) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
    let tid_steer = thread_id.to_owned();

    let thread_actions: Memo<Vec<PendingAction>> = computed(move || {
        ui.snapshot.with(|s| {
            s.pending_actions
                .iter()
                .filter(|a| pending_action_matches_thread(&a.thread_id, &tid))
                .cloned()
                .collect()
        })
    });

    let swarm_is_live: Memo<bool> = computed(move || {
        orch.swarm_data
            .with(|d| d.swarm.as_ref().is_some_and(|s| s.status.is_active()))
    });

    let banner_state: Memo<RosterBannerState> = computed(move || {
        orch.swarm_data.with(|d| {
            if d.loading && d.swarm.is_none() {
                RosterBannerState::LoadingOnly
            } else if !d.error.is_empty() && d.swarm.is_none() && d.roster.is_empty() {
                RosterBannerState::ErrorOnly(d.error.clone())
            } else if !d.error.is_empty() {
                RosterBannerState::ErrorBanner(d.error.clone())
            } else {
                RosterBannerState::None
            }
        })
    });

    let show_body: Memo<bool> = computed(move || {
        !matches!(
            banner_state.get(),
            RosterBannerState::LoadingOnly | RosterBannerState::ErrorOnly(_)
        )
    });

    let progress_summary_state: Memo<ProgressSummaryView> = computed(move || {
        orch.swarm_data.with(|d| {
            let swarm_status = d
                .swarm
                .as_ref()
                .map(|s| s.status)
                .unwrap_or(SwarmStatus::Active);
            let plan_progress = compute_swarm_plan_progress(&d.plan_steps);
            let (summary_line, progress_ratio) =
                format_swarm_overview_summary(plan_progress, &d.roster, swarm_status);
            let any_failed = swarm_status == SwarmStatus::Failed
                || d.roster
                    .iter()
                    .any(|w| classify_agent_run_enum(w.status) == AgentRunVisualState::Failed);
            ProgressSummaryView {
                summary_line,
                progress_ratio,
                any_failed,
            }
        })
    });

    let plan_checklist_state: Memo<PlanChecklistView> = computed(move || {
        orch.swarm_data.with(|d| {
            let plan_progress = compute_swarm_plan_progress(&d.plan_steps);
            let mut owner_to_run_id: BTreeMap<String, String> = BTreeMap::new();
            if !d.plan_steps.is_empty() {
                for w in &d.roster {
                    if let Some(ref rn) = w.roster_name {
                        let key = normalize_handle(rn);
                        if !key.is_empty() {
                            owner_to_run_id.insert(key, w.id.clone());
                        }
                    }
                    let role_key = normalize_handle(&w.role);
                    if !role_key.is_empty() {
                        owner_to_run_id
                            .entry(role_key)
                            .or_insert_with(|| w.id.clone());
                    }
                }
            }
            PlanChecklistView {
                plan_steps: d.plan_steps.clone(),
                plan_progress,
                owner_to_run_id,
            }
        })
    });

    let approvals_state: Memo<Vec<RosterApprovalView>> = computed(move || {
        let pending_actions = thread_actions.get();
        let worker_approvals: Vec<(String, String)> = orch.swarm_data.with(|d| {
            d.roster
                .iter()
                .filter_map(|worker| {
                    if classify_agent_run_enum(worker.status)
                        == AgentRunVisualState::WaitingPermission
                        && let Some(ref aid) = worker.pending_action_id
                    {
                        Some((run_display_label(worker), aid.clone()))
                    } else {
                        None
                    }
                })
                .collect()
        });
        let mut approvals = Vec::new();
        let mut seen_action_ids: BTreeSet<String> = BTreeSet::new();
        for (worker_label, aid) in worker_approvals {
            if let Some(pa) = lookup_inline_pending_action(&pending_actions, &aid)
                && seen_action_ids.insert(aid.clone())
            {
                approvals.push(RosterApprovalView {
                    worker_label: Some(worker_label),
                    action_id: aid,
                    pending_action: pa,
                });
            }
        }
        for pa in &pending_actions {
            if pa.status.is_open()
                && seen_action_ids.insert(pa.id.clone())
                && let Some(tag) = pending_action_source_tag(pa)
            {
                approvals.push(RosterApprovalView {
                    worker_label: Some(tag),
                    action_id: pa.id.clone(),
                    pending_action: Some(pa.clone()),
                });
            }
        }
        approvals
    });

    let board_entry_meta: Memo<BoardEntryMeta> = computed(move || {
        let tab = orch.tab.get();
        let (sw_id, sw_head, sw_preview) = orch.swarm_data.with(|d| {
            (
                d.swarm_id.clone(),
                d.board_head_seq,
                d.latest_board_preview.clone(),
            )
        });
        let (b_len, b_head, b_seen, b_last) = orch.board_data.with(|b| {
            if !sw_id.is_empty() && b.swarm_id == sw_id {
                let last = b
                    .messages
                    .last()
                    .map(|m| (m.seq, m.sender.clone(), m.text.clone(), m.created_at));
                (b.messages.len() as u64, b.head_seq, b.last_seen_seq, last)
            } else {
                (0, 0, 0, None)
            }
        });
        let head = sw_head.max(b_head);
        let count = head.max(b_len);
        let unread = board_unread_count(tab, head, b_seen);
        let latest_preview = match (b_last, sw_preview) {
            (Some((b_seq, b_sender, b_text, b_at)), Some(sw)) => {
                if sw.seq > b_seq {
                    Some((sw.sender, sw.text, sw.at))
                } else {
                    Some((b_sender, b_text, b_at))
                }
            }
            (Some((_, b_sender, b_text, b_at)), None) => Some((b_sender, b_text, b_at)),
            (None, Some(sw)) => Some((sw.sender, sw.text, sw.at)),
            (None, None) => None,
        };
        BoardEntryMeta {
            count,
            unread,
            latest_preview,
        }
    });

    let board_preview_memo: Memo<Option<(String, String, u64)>> =
        computed(move || board_entry_meta.with(|m| m.latest_preview.clone()));

    let worker_ids: Memo<Vec<String>> = computed(move || {
        orch.swarm_data
            .with(|d| d.roster.iter().map(|w| w.id.clone()).collect())
    });

    let worker_count: Memo<usize> = computed(move || worker_ids.with(Vec::len));

    let body_scroll = scroll()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .child(dynamic(move || {
            if !show_body.get() {
                return match banner_state.get() {
                    RosterBannerState::LoadingOnly => view()
                        .w_full()
                        .min_w(px(0.))
                        .bg(BACKGROUND)
                        .px_3()
                        .py_2p5()
                        .child(muted("Loading…").text_size(px(12.)))
                        .into_element(),
                    RosterBannerState::ErrorOnly(err) => view()
                        .w_full()
                        .min_w(px(0.))
                        .bg(BACKGROUND)
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(label(err).text_size(px(12.)).text_color(DANGER))
                        .into_element(),
                    _ => view().into_element(),
                };
            }

            // 0. Non-fatal error banner (narrow Memo).
            let error_banner_section = dynamic(move || {
                if let RosterBannerState::ErrorBanner(err) = banner_state.get() {
                    view()
                        .w_full()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(label(err).text_size(px(12.)).text_color(DANGER))
                        .into_element()
                } else {
                    view().into_element()
                }
            });

            // 1. Progress Strip & Plan (isolated summary/bar Memo vs Plan checklist Memo so
            //    worker Running <-> Waiting count changes never remount Plan toggle or @owner buttons).
            let progress_summary_el = dynamic(move || {
                let ps = progress_summary_state.get();
                let mut strip = view().w_full().min_w(px(0.)).gap_1p5().child(
                    label(ps.summary_line)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(TEXT)
                        .tabular_nums()
                        .truncate()
                        .min_w(px(0.)),
                );
                if let Some((done, total)) = ps.progress_ratio
                    && total > 0
                {
                    let frac = (done as f32 / total as f32).clamp(0.0, 1.0);
                    let fill_color = if ps.any_failed {
                        DANGER
                    } else if done >= total {
                        SUCCESS
                    } else {
                        ACCENT
                    };
                    strip = strip.child(
                        view()
                            .w_full()
                            .h(px(3.))
                            .rounded_full()
                            .bg(INSET)
                            .overflow_hidden()
                            .child(
                                view()
                                    .h_full()
                                    .w(Percentage(frac))
                                    .rounded_full()
                                    .bg(fill_color),
                            ),
                    );
                }
                strip.into_element()
            });

            let plan_checklist_el = dynamic(move || {
                let plan = plan_checklist_state.get();
                if plan.plan_steps.is_empty() {
                    return view().into_element();
                }
                let active_step_label = plan
                    .plan_steps
                    .iter()
                    .find(|s| {
                        matches!(
                            s.status.trim().to_ascii_lowercase().as_str(),
                            "running" | "in_progress"
                        )
                    })
                    .map(|s| format!("Current: {}", truncate_inline(&s.label, 80)));
                let toggle_text = active_step_label.unwrap_or_else(|| {
                    if let Some(p) = plan.plan_progress {
                        format!("Plan · {}/{} done", p.done, p.total)
                    } else {
                        format!("Plan · {} steps", plan.plan_steps.len())
                    }
                });
                let plan_steps_owned = plan.plan_steps;
                let owner_to_run_id = plan.owner_to_run_id;

                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_1p5()
                    .child(
                        press_target()
                            .w_full()
                            .min_w(px(0.))
                            .py_0p5()
                            .px_1()
                            .rounded(px(RADIUS_SM))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .on_press(move || orch.plan_expanded.update(|v| *v = !*v))
                            .child(
                                muted(move || {
                                    if orch.plan_expanded.get() {
                                        "▾"
                                    } else {
                                        "▸"
                                    }
                                })
                                .text_size(px(10.5))
                                .flex_shrink_0(),
                            )
                            .child(
                                muted(toggle_text)
                                    .text_size(px(11.5))
                                    .tabular_nums()
                                    .truncate()
                                    .min_w(px(0.))
                                    .flex_1(),
                            ),
                    )
                    .child(when(
                        move || orch.plan_expanded.get(),
                        move || {
                            let mut checklist =
                                view().w_full().min_w(px(0.)).pl_2().pt_0p5().gap_1();
                            for step in &plan_steps_owned {
                                let (glyph, color) = plan_step_glyph_and_color(&step.status);
                                let is_muted_step = matches!(
                                    step.status.trim().to_ascii_lowercase().as_str(),
                                    "done" | "completed" | "skipped"
                                );
                                let mut step_row = view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        text(glyph)
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(color)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        label(step.label.clone())
                                            .text_size(px(11.5))
                                            .text_color(if is_muted_step { MUTED } else { TEXT })
                                            .flex_1()
                                            .min_w(px(0.)),
                                    );
                                if let Some(owner) = step
                                    .owner
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    let owner_display =
                                        format!("@{}", owner.trim_start_matches('@'));
                                    if let Some(run_id) =
                                        owner_to_run_id.get(&normalize_handle(owner)).cloned()
                                    {
                                        step_row = step_row.child(
                                            press_target()
                                                .px_1()
                                                .py(px(1.))
                                                .rounded(px(RADIUS_SM))
                                                .hover(|s| s.bg(INSET))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .flex_shrink_0()
                                                .on_press(move || {
                                                    select_transcript_worker(ui, run_id.clone())
                                                })
                                                .child(
                                                    muted(owner_display)
                                                        .font_family(MONO_FONT)
                                                        .text_size(px(10.5)),
                                                ),
                                        );
                                    } else {
                                        step_row = step_row.child(
                                            muted(owner_display)
                                                .font_family(MONO_FONT)
                                                .text_size(px(10.5))
                                                .flex_shrink_0(),
                                        );
                                    }
                                }
                                checklist = checklist.child(step_row);
                            }
                            checklist
                        },
                    ))
                    .into_element()
            });

            let progress_section = view()
                .w_full()
                .min_w(px(0.))
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(BORDER)
                .gap_1p5()
                .child(progress_summary_el)
                .child(plan_checklist_el);

            // 2. Approvals Section (conditional — narrow Memo; 2px ATTENTION rail).
            let approvals_section = dynamic(move || {
                let approvals = approvals_state.get();
                if approvals.is_empty() {
                    return view().into_element();
                }
                let mut approvals_body = view()
                    .flex_1()
                    .min_w(px(0.))
                    .pl_2p5()
                    .pr_3()
                    .py_2()
                    .gap_2()
                    .child(
                        text(format!("APPROVALS · {}", approvals.len()))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ATTENTION),
                    );
                for (idx, item) in approvals.into_iter().enumerate() {
                    if idx > 0 {
                        approvals_body = approvals_body.child(hairline_sep());
                    }
                    approvals_body = approvals_body.child(render_roster_approval_row(
                        ui,
                        item.worker_label,
                        item.action_id,
                        item.pending_action,
                    ));
                }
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
                            .bg(ATTENTION),
                    )
                    .child(approvals_body)
                    .into_element()
            });

            // 3. Board Top Entry (MUST be ABOVE Workers; stable press_target preserves hover).
            let board_section = press_target()
                .w_full()
                .min_w(px(0.))
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(BORDER)
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .flex_col()
                .gap_1()
                .on_press(move || select_inspector_tab(ui, InspectorTab::Board))
                .child(
                    view()
                        .w_full()
                        .min_w(px(0.))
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
                                .child(
                                    muted(move || {
                                        format!("BOARD · {}", board_entry_meta.with(|m| m.count))
                                    })
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .tabular_nums(),
                                )
                                .child(when(
                                    move || board_entry_meta.with(|m| m.unread > 0),
                                    || {
                                        view()
                                            .w(px(5.))
                                            .h(px(5.))
                                            .rounded_full()
                                            .bg(ACCENT)
                                            .flex_shrink_0()
                                    },
                                )),
                        )
                        .child(muted("›").text_size(px(12.)).flex_shrink_0()),
                )
                .child(dynamic(move || {
                    let Some((sender, body_text, at)) = board_preview_memo.get() else {
                        return view().into_element();
                    };
                    let sender_clean = sender.trim().trim_start_matches('@');
                    let preview_line =
                        format!("@{sender_clean}: {}", truncate_inline(&body_text, 100));
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            muted(preview_line)
                                .text_size(px(11.5))
                                .truncate()
                                .min_w(px(0.))
                                .flex_1(),
                        )
                        .children(desktop_live_relative_time_el(ui, at))
                        .into_element()
                }));

            // 4. Workers List (WORKERS · N) — stable per-worker press_target rows keyed on ordered worker_ids.
            let workers_header = view()
                .w_full()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    muted(move || format!("WORKERS · {}", worker_count.get()))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .tabular_nums(),
                );

            let workers_list = view().w_full().min_w(px(0.)).bg(BACKGROUND).child(each(
                move || worker_ids.get(),
                |wid| wid.clone(),
                move |wid_sig, _| {
                    let wid = wid_sig.get_untracked();
                    let wid_lookup = wid.clone();
                    let wid_open = wid;
                    let row_memo: Memo<Option<WorkerRowView>> = computed(move || {
                        orch.swarm_data.with(|d| {
                            let worker = d.roster.iter().find(|w| w.id == wid_lookup)?;
                            let st = classify_agent_run_enum(worker.status);
                            let (summary_text, summary_is_error) = if st
                                == AgentRunVisualState::Failed
                                && let Some(err) = worker
                                    .error
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                            {
                                (truncate_inline(err, 120), true)
                            } else if let Some(act) = worker
                                .latest_activity
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                (truncate_inline(act, 120), false)
                            } else if !worker.task.trim().is_empty() {
                                (truncate_inline(&worker.task, 120), false)
                            } else {
                                (agent_run_status_label(st).to_owned(), false)
                            };
                            Some(WorkerRowView {
                                state: st,
                                worker_label: run_display_label(worker),
                                summary_text,
                                summary_is_error,
                            })
                        })
                    });
                    let state_memo: Memo<AgentRunVisualState> = computed(move || {
                        row_memo.with(|r| {
                            r.as_ref()
                                .map(|v| v.state)
                                .unwrap_or(AgentRunVisualState::Waiting)
                        })
                    });

                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_stretch()
                        .border_b_1()
                        .border_color(BORDER)
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .on_press(move || select_transcript_worker(ui, wid_open.clone()))
                        .child(
                            view()
                                .w(px(2.))
                                .flex_shrink_0()
                                .self_stretch()
                                .bg(move || agent_run_rail_color(state_memo.get())),
                        )
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.))
                                .pl_2p5()
                                .pr_3()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(dynamic(move || desktop_status_indicator(state_memo.get())))
                                .child(
                                    text(move || {
                                        row_memo.with(|r| {
                                            r.as_ref()
                                                .map(|v| v.worker_label.clone())
                                                .unwrap_or_default()
                                        })
                                    })
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(TEXT)
                                    .flex_shrink_0(),
                                )
                                .child(
                                    text(move || {
                                        row_memo.with(|r| {
                                            r.as_ref()
                                                .map(|v| v.summary_text.clone())
                                                .unwrap_or_default()
                                        })
                                    })
                                    .text_size(px(11.5))
                                    .text_color(move || {
                                        row_memo.with(|r| {
                                            if r.as_ref().is_some_and(|v| v.summary_is_error) {
                                                DANGER
                                            } else {
                                                MUTED
                                            }
                                        })
                                    })
                                    .truncate()
                                    .min_w(px(0.))
                                    .flex_1(),
                                )
                                .child(muted("›").text_size(px(12.)).flex_shrink_0()),
                        )
                },
            ));

            view()
                .w_full()
                .min_w(px(0.))
                .bg(BACKGROUND)
                .child(error_banner_section)
                .child(progress_section)
                .child(approvals_section)
                .child(board_section)
                .child(workers_header)
                .child(workers_list)
                .into_element()
        }));

    // 5. Bottom Steer Bar (ONLY when swarm.status.is_active(); narrow Memo preserves input focus).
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
                    .placeholder("Message swarm…")
                    .flex_1()
                    .min_w(px(0.))
                    .h(px(26.))
                    .px_2()
                    .rounded(px(RADIUS_SM))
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
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(body_scroll)
        .child(steer_bar)
}
