use super::*;
use canban_types::{MergeStrategy, WorkflowDefinition, WorkflowStep};
use serde_json::json;

fn ordered_steps(definition: &WorkflowDefinition, root: Option<&str>) -> Vec<String> {
    let mut order = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    fn walk(
        id: &str,
        definition: &WorkflowDefinition,
        seen: &mut std::collections::BTreeSet<String>,
        order: &mut Vec<String>,
    ) {
        if !seen.insert(id.to_owned()) {
            return;
        }
        let Some(step) = definition.steps.get(id) else {
            return;
        };
        if !matches!(step, WorkflowStep::Complete) {
            order.push(id.to_owned());
        }
        if let Some(next) = step.next() {
            walk(next, definition, seen, order);
        }
        if let WorkflowStep::Condition {
            then, otherwise, ..
        } = step
        {
            walk(then, definition, seen, order);
            walk(otherwise, definition, seen, order);
        }
    }
    if let Some(root) = root {
        walk(root, definition, &mut seen, &mut order);
    }
    for id in definition.entries.values() {
        walk(id, definition, &mut seen, &mut order);
    }
    for id in definition.steps.keys() {
        walk(id, definition, &mut seen, &mut order);
    }
    order
}

fn step_badge_label(id: &str, step: &WorkflowStep) -> String {
    match step {
        WorkflowStep::Agent { bot, runtime, .. } => {
            let role = id.strip_prefix("agent:").unwrap_or(id);
            if let Some(b) = bot.as_deref() {
                format!("{role} (@{b})")
            } else if let Some(rt) = runtime.as_deref() {
                format!("{role} ({})", crate::sessions::runtime_display_label(rt))
            } else {
                role.to_owned()
            }
        }
        WorkflowStep::Script { shell, .. } => {
            let name = id.strip_prefix("script:").unwrap_or(id);
            match shell.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => format!("Script · {name} ({s})"),
                None => format!("Script · {name}"),
            }
        }
        WorkflowStep::Move { column, .. } => format!("→ {column}"),
        WorkflowStep::Approval { .. } => "Approval".into(),
        WorkflowStep::Deliver {
            strategy,
            sync_upstream,
            test_command,
            ..
        } => {
            let strat = match strategy {
                MergeStrategy::Rebase => "Queue merge",
                MergeStrategy::Squash => "Queue squash",
                MergeStrategy::Merge => "Queue merge commit",
            };
            let sync = if *sync_upstream { "Sync" } else { "Local" };
            let gate = if test_command
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                "tested"
            } else {
                "no tests"
            };
            format!("{strat} · {sync} · {gate}")
        }
        WorkflowStep::Condition { .. } => "Rule check".into(),
        WorkflowStep::Notify { .. } => "Notify".into(),
        WorkflowStep::Admit { agent_slot, .. } => {
            if *agent_slot {
                "Wait for free Agent".into()
            } else {
                "Plan-ahead limit".into()
            }
        }
        WorkflowStep::BotPost { bot, .. } => format!("Bot post · @{bot}"),
        WorkflowStep::BotAsk { bot, .. } => format!("Bot ask · @{bot}"),
        WorkflowStep::Parallel { .. } => {
            let name = id.strip_prefix("parallel:").unwrap_or(id);
            if name == "review" {
                "Adversarial review".into()
            } else {
                name.to_owned()
            }
        }
        WorkflowStep::Complete => "Done".into(),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct MergeQueueInfo {
    pos: usize,
    total: usize,
    head_card_num: Option<u64>,
    head_pause: Option<String>,
    head_resolving: bool,
}

#[derive(Clone, PartialEq)]
struct WorkflowPanelModel {
    card_id: String,
    card_active: bool,
    card_has_worktree: bool,
    card_delivery_none: bool,
    card_pr_merged: bool,
    card_hold_auto_merge: bool,
    card_reason: Option<String>,
    runs: Vec<canban_types::WorkflowRun>,
    has_any_active_run: bool,
    idle_deliver_workflow: Option<(String, String)>,
    had_previous_run: bool,
    att_profiles: std::collections::BTreeMap<String, (String, Option<u64>, bool, Option<String>)>,
    queue_info: Option<MergeQueueInfo>,
    active_batch: Option<(canban_types::MergeBatch, usize, usize, String)>,
}

pub(super) fn render(
    ui: Ui,
    disclosure: DisclosureState<super::TaskDisclosureKey>,
) -> impl IntoElement {
    let rework_open = signal(false);
    let rework_text = signal(String::new());
    let breaker_menu_open = signal(false);
    let replay_confirm_step: Signal<Option<(String, String)>> = signal(None);
    let model = computed(move || {
        let card_id = ui.card_id();
        let card_opt = ui.current_card();
        let (
            runs,
            has_any_active_run,
            idle_deliver_workflow,
            had_previous_run,
            att_profiles,
            queue_info,
            active_batch,
        ) = ui.snapshot.with(|s| {
            let att_profiles: std::collections::BTreeMap<
                String,
                (String, Option<u64>, bool, Option<String>),
            > = s
                .terminals
                .iter()
                .filter_map(|t| {
                    let a = t.agent.as_ref()?;
                    if a.card_id != card_id {
                        return None;
                    }
                    let started_at = crate::components::activity::agent_started_at(s, t);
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
                    let err = a.error.clone().or_else(|| {
                        core_replaced
                            .then(|| "Runtime restarted; retry to start on current session".into())
                    });
                    Some((
                        t.id.clone(),
                        (
                            crate::sessions::bot_or_runtime_label(&s.bots, &a.profile.id),
                            started_at,
                            retryable,
                            err,
                        ),
                    ))
                })
                .collect();
            let card_runs: Vec<_> = s
                .workflow_runs
                .iter()
                .filter(|r| r.card_id.as_deref() == Some(card_id.as_str()))
                .collect();
            let active_visible = card_runs
                .iter()
                .filter(|r| r.active())
                .map(|r| (*r).clone())
                .collect::<Vec<_>>();
            let any_active = !active_visible.is_empty();
            let had_prev = !card_runs.is_empty();
            let idle_deliver = if !any_active && let Some(c) = &card_opt {
                let enabled_ids: std::collections::BTreeSet<&str> = s
                    .workflow_sources
                    .iter()
                    .filter(|src| src.project_id == c.project_id && src.enabled)
                    .map(|src| src.workflow_id.as_str())
                    .collect();
                let mut latest = std::collections::BTreeMap::new();
                for w in s
                    .workflow_revisions
                    .iter()
                    .filter(|w| w.project_id == c.project_id)
                {
                    if enabled_ids.is_empty() || enabled_ids.contains(w.workflow_id.as_str()) {
                        latest.insert(w.workflow_id.clone(), w);
                    }
                }
                latest.into_values().find_map(|w| {
                    let stage_has_deliver = c.stage == "review"
                        || w.definition.entries.get(&c.stage).is_some_and(|k| {
                            matches!(
                                w.definition.steps.get(k),
                                Some(WorkflowStep::Deliver { .. })
                            )
                        });
                    if !stage_has_deliver {
                        return None;
                    }
                    w.definition.steps.iter().find_map(|(k, st)| match st {
                        WorkflowStep::Deliver { .. } => {
                            Some((w.definition.name.clone(), step_badge_label(k, st)))
                        }
                        _ => None,
                    })
                })
            } else {
                None
            };
            let queue_info = s.merge_queue_status(&card_id).map(|(pos, total, head)| {
                let head_card_num = head.card_id.as_deref().and_then(|head_cid| {
                    s.cards.iter().find(|c| c.id == head_cid).map(|c| c.number)
                });
                let head_pause = head.queue_pause_reason().map(str::to_owned);
                let head_resolving = matches!(
                    head.state.as_str(),
                    "waiting_agent" | "running" | "waiting_batch"
                );
                MergeQueueInfo {
                    pos,
                    total,
                    head_card_num,
                    head_pause,
                    head_resolving,
                }
            });
            let active_batch = s
                .active_merge_batch_for_card(&card_id)
                .map(|(b, idx, total)| {
                    let actor = crate::sessions::bot_or_runtime_label(&s.bots, &b.profile_id);
                    (b.clone(), idx, total, actor)
                });
            (
                active_visible,
                any_active,
                idle_deliver,
                had_prev,
                att_profiles,
                queue_info,
                active_batch,
            )
        });
        let card_reason = card_opt.as_ref().and_then(|c| {
            c.human_gate
                .as_ref()
                .map(|g| g.reason.clone())
                .or_else(|| c.attention.clone())
                .filter(|r| !r.trim().is_empty())
        });
        WorkflowPanelModel {
            card_id,
            card_active: card_opt.as_ref().is_some_and(|c| c.active()),
            card_has_worktree: card_opt.as_ref().is_some_and(|c| c.worktree.is_some()),
            card_delivery_none: card_opt.as_ref().is_some_and(|c| c.delivery.is_none()),
            card_pr_merged: card_opt
                .as_ref()
                .is_some_and(|c| c.pull_request.as_ref().is_some_and(|p| p.merged)),
            card_hold_auto_merge: card_opt.as_ref().is_some_and(|c| c.hold_auto_merge),
            card_reason,
            runs,
            has_any_active_run,
            idle_deliver_workflow,
            had_previous_run,
            att_profiles,
            queue_info,
            active_batch,
        }
    });
    dynamic(move || {
        let WorkflowPanelModel {
            card_id,
            card_active,
            card_has_worktree,
            card_delivery_none,
            card_pr_merged,
            card_hold_auto_merge,
            card_reason,
            runs,
            has_any_active_run,
            idle_deliver_workflow,
            had_previous_run,
            att_profiles,
            queue_info,
            active_batch,
        } = model.get();

        if runs.is_empty()
            && !has_any_active_run
            && card_active
            && card_has_worktree
            && card_delivery_none
            && !card_pr_merged
            && let Some((wf_name, badge_text)) = idle_deliver_workflow
        {
            let cid = card_id.clone();
            let held = card_hold_auto_merge;
            let hold_cid = card_id.clone();
            let state_label = if held {
                "Auto-merge held"
            } else if had_previous_run {
                "Auto-merge stopped"
            } else {
                "Ready to merge"
            };
            let mut actions = view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .flex_shrink_0();
            actions = actions.child(
                compact_action(
                    if held {
                        "Resume auto-merge"
                    } else {
                        "Hold auto-merge"
                    },
                    Variant::Secondary,
                    move |_| {
                        let rev = ui.current_card().map(|c| c.revision).unwrap_or(0);
                        crate::presenter::hold_auto_merge(ui, &hold_cid, rev, !held);
                    },
                )
                .disabled(move || {
                    ui.is_method_pending("workflow.deliver")
                        || ui.is_method_pending("card.hold_auto_merge")
                }),
            );
            actions = actions.child(
                compact_action(
                    move || {
                        if ui.is_method_pending("workflow.deliver") {
                            "Merging…"
                        } else if had_previous_run {
                            "Retry auto-merge"
                        } else {
                            "Trigger auto-merge"
                        }
                    },
                    Variant::Primary,
                    move |_| {
                        if let Some(card) = ui.current_card() {
                            dispatch(
                                ui,
                                "workflow.deliver",
                                json!({"card_id":cid,"revision":card.revision}),
                            );
                        }
                    },
                )
                .disabled(move || ui.is_method_pending("workflow.deliver")),
            );
            let mut body = view()
                .p_2()
                .gap_2()
                .border_t_1()
                .border_color(BORDER)
                .bg(INSET)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            label(format!("{wf_name} · {state_label}"))
                                .font_weight(FontWeight::MEDIUM)
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .child(actions),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(status(format!("○ {badge_text}"), Tone::Neutral)),
                );
            if let Some(reason) = card_reason {
                body = body.child(notice(reason, Tone::Attention));
            }
            return body.into_element();
        }

        view().gap_2().children(
            runs.into_iter()
                .rev()
                .map(|run| {
                    let root = run
                        .history
                        .iter()
                        .find_map(|h| h["step"].as_str())
                        .or_else(|| run.definition.entries.values().next().map(String::as_str));
                    let steps = ordered_steps(&run.definition, root);
                    let has_deliver = run
                        .definition
                        .steps
                        .values()
                        .any(|s| matches!(s, WorkflowStep::Deliver { .. }));
                    let is_deliver_step = run.step.as_ref().is_some_and(|k| {
                        matches!(
                            run.definition.steps.get(k),
                            Some(WorkflowStep::Deliver { .. })
                        )
                    });
                    let is_script_step = run.step_is_script();

                    let active_agent_meta = run
                        .terminal_id
                        .as_ref()
                        .and_then(|tid| att_profiles.get(tid));
                    let active_profile = active_agent_meta.map(|(p, _, _, _)| p.as_str());
                    let active_agent_started_at = active_agent_meta.and_then(|(_, ts, _, _)| *ts);
                    let active_agent_retryable = active_agent_meta.is_some_and(|(_, _, r, _)| *r);
                    let active_agent_error = active_agent_meta.and_then(|(_, _, _, e)| e.clone());
                    let agent_retryable = !is_deliver_step
                        && active_agent_retryable
                        && matches!(run.state.as_str(), "waiting_agent" | "running" | "blocked");
                    let deliver_retryable = is_deliver_step
                        && (matches!(run.state.as_str(), "failed" | "blocked")
                            || (run.state == "waiting_agent"
                                && (run.error.is_some() || active_agent_retryable)));
                    let mut stepper = view().flex_row().flex_wrap().items_center().gap_1();
                    for (idx, step_id) in steps.iter().enumerate() {
                        let step = &run.definition.steps[step_id];
                        let is_current = run.step.as_ref() == Some(step_id) && run.active();
                        let is_done = !is_current
                            && (run.outputs.contains_key(step_id)
                                || run
                                    .history
                                    .iter()
                                    .any(|h| h["step"] == *step_id && h["event"] == "completed"));
                        let script_out = matches!(step, WorkflowStep::Script { .. })
                            .then(|| run.outputs.get(step_id))
                            .flatten();
                        let script_failed_continued =
                            script_out.is_some_and(|o| o["outcome"] == "failed_continued");
                        let marker = if is_current {
                            "●"
                        } else if script_failed_continued {
                            "!"
                        } else if is_done {
                            "✓"
                        } else {
                            "○"
                        };
                        let mut badge_label = step_badge_label(step_id, step);
                        if is_current
                            && matches!(step, WorkflowStep::Deliver { .. })
                            && matches!(run.state.as_str(), "waiting_agent" | "running")
                            && !deliver_retryable
                            && let Some(actor) = active_profile
                            && actor != "Task Agent"
                        {
                            badge_label = format!("{badge_label} ({actor})");
                        }
                        if let Some(out) = script_out {
                            if out["timed_out"] == true {
                                badge_label = format!("{badge_label} (timeout)");
                            } else if let Some(code) = out["exit_code"].as_i64()
                                && code != 0
                            {
                                badge_label = format!("{badge_label} (exit {code})");
                            }
                        }
                        let tone = if is_current {
                            if run.state == "failed" {
                                Tone::Danger
                            } else if matches!(
                                run.state.as_str(),
                                "waiting_approval" | "stale" | "blocked"
                            ) || deliver_retryable
                                || agent_retryable
                            {
                                Tone::Attention
                            } else {
                                Tone::Info
                            }
                        } else if script_failed_continued {
                            Tone::Attention
                        } else if is_done {
                            Tone::Success
                        } else {
                            Tone::Neutral
                        };
                        let is_failed_step = (is_current && run.state == "failed")
                            || script_failed_continued
                            || script_out.is_some_and(|o| {
                                o["timed_out"] == true
                                    || o["exit_code"].as_i64().is_some_and(|c| c != 0)
                            });
                        let parallel_progress = if is_current
                            && matches!(step, WorkflowStep::Parallel { .. })
                            && run.state == "waiting_parallel"
                        {
                            let total = match step {
                                WorkflowStep::Parallel { branches, .. } => branches.len(),
                                _ => 0,
                            };
                            let done_n = run.inputs["parallel_state"]["branches"]
                                .as_object()
                                .map(|m| {
                                    m.values()
                                        .filter(|v| {
                                            matches!(
                                                v["status"].as_str(),
                                                Some("completed" | "failed" | "timed_out" | "cancelled")
                                            )
                                        })
                                        .count()
                                })
                                .unwrap_or(0);
                            Some(format!("{done_n}/{total}"))
                        } else {
                            None
                        };
                        let chip_el: AnyElement = if is_current
                            && matches!(
                                run.state.as_str(),
                                "waiting_agent" | "running" | "waiting_script" | "waiting_parallel"
                            )
                            && !deliver_retryable
                            && !agent_retryable
                            && let Some(elapsed_base) =
                                crate::components::activity::workflow_step_elapsed(
                                    &run,
                                    step_id,
                                    ui.runtime_clock.get_untracked(),
                                    active_agent_started_at,
                                )
                        {
                            let start_ts = ui
                                .runtime_clock
                                .get_untracked()
                                .saturating_sub(elapsed_base);
                            let base_prefix = if let Some(ref prog) = parallel_progress {
                                format!("{marker} {badge_label} {prog}")
                            } else {
                                format!("{marker} {badge_label}")
                            };
                            status(
                                move || {
                                    let dur = crate::components::activity::compact_duration(
                                        ui.runtime_clock.get().saturating_sub(start_ts),
                                    );
                                    format!("{base_prefix} · {dur}")
                                },
                                tone,
                            )
                            .into_element()
                        } else if is_failed_step
                            && let Some(elapsed_ms) =
                                crate::components::activity::workflow_step_elapsed(
                                    &run,
                                    step_id,
                                    ui.runtime_clock.get_untracked(),
                                    active_agent_started_at,
                                )
                        {
                            let dur = crate::components::activity::compact_duration(elapsed_ms);
                            status(format!("{marker} {badge_label} · {dur}"), tone).into_element()
                        } else if let Some(ref prog) = parallel_progress {
                            status(format!("{marker} {badge_label} {prog}"), tone).into_element()
                        } else {
                            // Calm default stepper: icon/dot + step name only.
                            status(format!("{marker} {badge_label}"), tone).into_element()
                        };

                        let chip_item: AnyElement = if is_done || is_current {
                            let click_run_id = run.id.clone();
                            let click_step_id = step_id.clone();
                            let is_script_click = matches!(step, WorkflowStep::Script { .. });
                            press_target()
                                .rounded(px(RADIUS_SM))
                                .hover(|s| s.bg(SELECTED))
                                .on_press(move || {
                                    if is_script_click {
                                        disclosure.toggle(
                                            super::TaskDisclosureKey::ProofScript(
                                                click_step_id.clone(),
                                            ),
                                        );
                                    } else {
                                        disclosure.toggle(
                                            super::TaskDisclosureKey::WorkflowStep {
                                                run_id: click_run_id.clone(),
                                                step_id: click_step_id.clone(),
                                            },
                                        );
                                    }
                                })
                                .child(chip_el)
                                .into_element()
                        } else {
                            chip_el
                        };
                        if idx > 0 {
                            stepper = stepper.child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(muted("→"))
                                    .child(chip_item),
                            );
                        } else {
                            stepper = stepper.child(chip_item);
                        }
                    }

                    let pending_action = move || {
                        ui.is_method_pending("workflow.decide")
                            || ui.is_method_pending("workflow.deliver")
                            || ui.is_method_pending("workflow.replay")
                            || ui.is_method_pending("workflow.stop")
                            || ui.is_method_pending("card.hold_auto_merge")
                    };
                    let has_circuit_breaker =
                        run.state == "waiting_approval" && run.circuit_breaker().is_some();

                    let mut actions = view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .flex_shrink_0();
                    if run.active() {
                        if has_deliver {
                            let held = card_hold_auto_merge;
                            let cid = card_id.clone();
                            actions = actions.child(
                                compact_action(
                                    if held {
                                        "Resume auto-merge"
                                    } else {
                                        "Hold auto-merge"
                                    },
                                    if held && !is_deliver_step {
                                        Variant::Primary
                                    } else {
                                        Variant::Secondary
                                    },
                                    move |_| {
                                        let rev = ui
                                            .current_card()
                                            .map(|c| c.revision)
                                            .unwrap_or(0);
                                        crate::presenter::hold_auto_merge(ui, &cid, rev, !held)
                                    },
                                )
                                .disabled(pending_action),
                            );
                        }
                        if (run.state == "waiting_approval" && !has_circuit_breaker)
                            || run.state == "stale"
                        {
                            if run.state == "waiting_approval" {
                                let id = run.id.clone();
                                let visit = run.visit;
                                actions = actions.child(
                                    compact_action(
                                        if is_deliver_step {
                                            "Retry auto-merge"
                                        } else if is_script_step {
                                            "Retry script"
                                        } else {
                                            "Approve and continue"
                                        },
                                        Variant::Primary,
                                        move |_| {
                                            if let Some(card) = ui.current_card() {
                                                if is_deliver_step {
                                                    dispatch(
                                                        ui,
                                                        "workflow.deliver",
                                                        json!({"card_id":card.id,"revision":card.revision}),
                                                    );
                                                } else {
                                                    dispatch(
                                                        ui,
                                                        "workflow.decide",
                                                        json!({"run_id":id,"visit":visit,"revision":card.revision,"decision":"approve"}),
                                                    );
                                                }
                                            }
                                        },
                                    )
                                    .disabled(pending_action),
                                );
                            }
                            let can_rework = run.state == "stale"
                                || run.step.as_ref().is_some_and(|k| {
                                    matches!(
                                        &run.definition.steps[k],
                                        WorkflowStep::Approval {
                                            rework: Some(_),
                                            ..
                                        } | WorkflowStep::Deliver {
                                            rework: Some(_),
                                            ..
                                        } | WorkflowStep::Script {
                                            on_failure: Some(_),
                                            ..
                                        }
                                    )
                                });
                            if can_rework {
                                let id = run.id.clone();
                                let visit = run.visit;
                                actions = actions.child(
                                    compact_action(
                                        "Request changes",
                                        Variant::Secondary,
                                        move |_| {
                                            if rework_open.get_untracked() {
                                                if let Some(card) = ui.current_card() {
                                                    let note = rework_text.get_untracked();
                                                    rework_open.set(false);
                                                    rework_text.set(String::new());
                                                    dispatch(
                                                        ui,
                                                        "workflow.decide",
                                                        json!({"run_id":id,"visit":visit,"revision":card.revision,"decision":"rework","feedback":note}),
                                                    );
                                                }
                                            } else if let Some(card) = ui.current_card() {
                                                dispatch(
                                                    ui,
                                                    "workflow.decide",
                                                    json!({"run_id":id,"visit":visit,"revision":card.revision,"decision":"rework"}),
                                                );
                                            }
                                        },
                                    )
                                    .disabled(pending_action),
                                );
                                actions = actions.child(compact_action(
                                    move || {
                                        if rework_open.get() {
                                            "Hide note"
                                        } else {
                                            "With note…"
                                        }
                                    },
                                    Variant::Quiet,
                                    move |_| rework_open.update(|v| *v = !*v),
                                ));
                            }
                        } else if (run.state == "waiting_delivery" && is_deliver_step)
                            || deliver_retryable
                        {
                            actions = actions.child(
                                compact_action(
                                    "Retry auto-merge",
                                    if deliver_retryable {
                                        Variant::Primary
                                    } else {
                                        Variant::Secondary
                                    },
                                    move |_| {
                                        if let Some(card) = ui.current_card() {
                                            dispatch(
                                                ui,
                                                "workflow.deliver",
                                                json!({"card_id":card.id,"revision":card.revision}),
                                            );
                                        }
                                    },
                                )
                                .disabled(pending_action),
                            );
                        } else if agent_retryable
                            && let Some(tid) = run.terminal_id.clone()
                        {
                            actions = actions.child(
                                compact_action_with_icon(
                                    Icon::Refresh,
                                    "Retry",
                                    Variant::Primary,
                                    move |_| {
                                        dispatch(
                                            ui,
                                            "execution.retry",
                                            json!({"terminal_id": tid}),
                                        );
                                    },
                                )
                                .disabled(pending_action),
                            );
                        }
                        if let Some((ref batch, _, _, _)) = active_batch
                            && matches!(batch.state.as_str(), "queued" | "running")
                        {
                            let thread_id = batch.thread_id.clone().or_else(|| {
                                run.inputs["batch_thread_id"].as_str().map(str::to_owned)
                            });
                            let fallback_cid = card_id.clone();
                            actions = actions.child(compact_action(
                                "Conversation ↗",
                                Variant::Secondary,
                                move |_| {
                                    if let Some(ref tid) = thread_id {
                                        crate::chats::open_thread(ui, tid.clone());
                                    } else {
                                        super::open_conversation(ui, &fallback_cid);
                                    }
                                },
                            ));
                        } else if is_deliver_step
                            && matches!(run.state.as_str(), "waiting_agent" | "running")
                            && run.inputs["conflict_attempts"].as_u64().unwrap_or(0) > 0
                        {
                            let fallback_cid = card_id.clone();
                            actions = actions.child(compact_action(
                                "Conversation ↗",
                                Variant::Secondary,
                                move |_| super::open_conversation(ui, &fallback_cid),
                            ));
                        }
                    }
                    let mut output_links = Vec::new();
                    for (step_key, output) in &run.outputs {
                        if let Some(path) = output["path"].as_str() {
                            let is_script = matches!(
                                run.definition.steps.get(step_key),
                                Some(WorkflowStep::Script { .. })
                            );
                            // Script outputs are already surfaced as clickable checks with inline
                            // bounded log drawers in the Proof Strip directly above.
                            if is_script {
                                continue;
                            }
                            let path = path.to_owned();
                            let card = card_id.clone();
                            let label_text = if run.outputs.len() > 1 {
                                format!(
                                    "Report ({})",
                                    step_key.strip_prefix("agent:").unwrap_or(step_key)
                                )
                            } else {
                                "Report".into()
                            };
                            output_links.push(compact_action(
                                label_text,
                                Variant::Quiet,
                                move |_| open_resource(ui, card.clone(), path.clone()),
                            ));
                        }
                    }

                    let batch_state_label = |batch: &canban_types::MergeBatch,
                                             idx: usize,
                                             total: usize,
                                             actor: &str,
                                             fallback: String| match batch.state.as_str() {
                        "integrating" => format!("Integrating batch ({idx} of {total})…"),
                        "testing" => format!("Testing batch ({idx} of {total})…"),
                        "queued" if actor != "Task Agent" => {
                            format!("Batch queued for {actor} ({idx} of {total})…")
                        }
                        "queued" => format!("Batch queued ({idx} of {total})…"),
                        "running" if actor != "Task Agent" => {
                            format!("Resolving batch ({actor} · {idx} of {total})…")
                        }
                        "running" => format!("Resolving batch ({idx} of {total})…"),
                        _ => fallback,
                    };
                    let state_label = match run.state.as_str() {
                        "stale" => "Changes required".to_owned(),
                        "waiting_batch" => {
                            if let Some((ref batch, idx, total, ref actor)) = active_batch {
                                batch_state_label(
                                    batch,
                                    idx,
                                    total,
                                    actor,
                                    format!("Batch {idx} of {total}…"),
                                )
                            } else {
                                "In merge batch…".to_owned()
                            }
                        }
                        "waiting_delivery" => {
                            if let Some((ref batch, idx, total, ref actor)) = active_batch {
                                batch_state_label(batch, idx, total, actor, "Merging…".to_owned())
                            } else if let Some(q) = &queue_info {
                                if q.pos > 1 {
                                    if q.head_resolving {
                                        if let Some(num) = q.head_card_num {
                                            format!(
                                                "Queued for merge (#{} of {} · waiting on #{num} conflict)",
                                                q.pos, q.total
                                            )
                                        } else {
                                            format!("Queued for merge (#{} of {})", q.pos, q.total)
                                        }
                                    } else {
                                        format!("Queued for merge (#{} of {})", q.pos, q.total)
                                    }
                                } else if run.queue_pause_reason().is_some() {
                                    "Merge queue waiting".to_owned()
                                } else {
                                    "Merging…".to_owned()
                                }
                            } else if run.queue_pause_reason().is_some() {
                                "Merge queue waiting".to_owned()
                            } else {
                                "Merging…".to_owned()
                            }
                        }
                        "waiting_capacity" => "Waiting for Agent slot…".to_owned(),
                        "waiting_script" => "Running script…".to_owned(),
                        "waiting_parallel" => "Reviewing…".to_owned(),
                        "waiting_agent" | "running" => {
                            if deliver_retryable {
                                "Auto-merge stopped".to_owned()
                            } else if agent_retryable {
                                "Agent interrupted".to_owned()
                            } else if run.inputs["conflict_attempts"].as_u64().unwrap_or(0) > 0 {
                                if let Some(actor) = active_profile
                                    && actor != "Task Agent"
                                {
                                    format!("Resolving merge conflict ({actor})…")
                                } else {
                                    "Resolving merge conflict…".to_owned()
                                }
                            } else {
                                "Agent running…".to_owned()
                            }
                        }
                        "blocked" => "Blocked".to_owned(),
                        "failed" if is_deliver_step => {
                            if card_hold_auto_merge {
                                "Auto-merge held".to_owned()
                            } else {
                                "Auto-merge failed".to_owned()
                            }
                        }
                        "failed" => "Workflow failed".to_owned(),
                        _ if is_deliver_step => {
                            if card_hold_auto_merge {
                                "Auto-merge held".to_owned()
                            } else {
                                "Auto-merge paused".to_owned()
                            }
                        }
                        _ => "Review required".to_owned(),
                    };
                    let active_step_start = (matches!(
                        run.state.as_str(),
                        "waiting_agent" | "running" | "waiting_script"
                    ) && !deliver_retryable
                        && !agent_retryable)
                    .then(|| {
                        let now_ms = ui.runtime_clock.get_untracked();
                        if let Some(step_id) = &run.step
                            && let Some(elapsed) =
                                crate::components::activity::workflow_step_elapsed(
                                    &run,
                                    step_id,
                                    now_ms,
                                    active_agent_started_at,
                                )
                        {
                            Some(now_ms.saturating_sub(elapsed))
                        } else {
                            active_agent_started_at.filter(|&t| t > 1_000_000_000_000)
                        }
                    })
                    .flatten();
                    let all_steps_are_scripts = run
                        .definition
                        .steps
                        .values()
                        .any(|s| matches!(s, WorkflowStep::Script { .. }))
                        && run.definition.steps.values().all(|s| {
                            matches!(s, WorkflowStep::Script { .. } | WorkflowStep::Complete)
                        });
                    let wf_title_prefix = if all_steps_are_scripts {
                        let proofs = super::proof_strip::extract_script_proofs(
                            std::slice::from_ref(&run),
                            &card_id,
                        );
                        if proofs.is_empty() {
                            format!("{} · {state_label}", run.definition.name)
                        } else {
                            let passed = proofs
                                .iter()
                                .filter(|p| p.state == super::proof_strip::ProofState::Passed)
                                .count();
                            format!(
                                "{} · {state_label} · {passed}/{} passed",
                                run.definition.name,
                                proofs.len()
                            )
                        }
                    } else {
                        format!("{} · {state_label}", run.definition.name)
                    };
                    let header_label = if let Some(start_ts) = active_step_start {
                        label(move || {
                            let dur = crate::components::activity::compact_duration(
                                ui.runtime_clock.get().saturating_sub(start_ts),
                            );
                            format!("{wf_title_prefix} · {dur}")
                        })
                    } else {
                        label(wf_title_prefix)
                    }
                    .font_weight(FontWeight::MEDIUM)
                    .flex_1()
                    .min_w(px(0.));
                    let mut body = view()
                        .p_2()
                        .gap_2()
                        .border_t_1()
                        .border_color(BORDER_SUBTLE)
                        .bg(INSET)
                        .child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(header_label.truncate())
                                .child(actions),
                        );
                    if !all_steps_are_scripts {
                        body = body.child(stepper);
                    }
                    if !output_links.is_empty() {
                        body = body.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_1()
                                .children(output_links),
                        );
                    }

                    // Distilled 2-action Human Gate circuit-breaker surface (zero nested borders).
                    if run.state == "waiting_approval"
                        && let Some(breaker) = run.circuit_breaker()
                    {
                        let breaker_run_id = run.id.clone();
                        let breaker_visit = run.visit;
                        let stop_run_id = run.id.clone();
                        let approve_run_id = run.id.clone();
                        let blocker_count = ui.index.with(|idx| {
                            idx.review_draft(&card_id)
                                .map(|d| {
                                    d.comments
                                        .iter()
                                        .filter(|c| {
                                            c.status.is_included()
                                                && c.severity
                                                    == Some(canban_types::ReviewSeverity::Blocker)
                                        })
                                        .count()
                                })
                                .unwrap_or(0)
                        });
                        let mut title_row = view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                text(format!(
                                    "Rework limit ({}/{})",
                                    breaker.step_count, breaker.step_limit
                                ))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT),
                            );
                        if blocker_count > 0 {
                            let cid_open = card_id.clone();
                            title_row = title_row.child(
                                press_target()
                                    .rounded(px(RADIUS_SM))
                                    .px_1()
                                    .hover(|s| s.bg(SELECTED))
                                    .on_press(move || {
                                        let _ = ui.files.workbench_notes_drawer_open.try_set(true);
                                        crate::review::open_card(ui, &cid_open);
                                    })
                                    .child(
                                        text(format!(
                                            "· {blocker_count} {} ↗",
                                            if blocker_count == 1 {
                                                "blocker"
                                            } else {
                                                "blockers"
                                            }
                                        ))
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(DANGER),
                                    ),
                            );
                        }
                        let mut gate_actions = view().flex_row().items_center().gap_2();
                        gate_actions = gate_actions.child(
                            compact_action(
                                "Rework +1",
                                Variant::Primary,
                                move |_| {
                                    if let Some(card) = ui.current_card() {
                                        let note = rework_text.get_untracked();
                                        rework_open.set(false);
                                        rework_text.set(String::new());
                                        dispatch(
                                            ui,
                                            "workflow.decide",
                                            json!({
                                                "run_id": breaker_run_id,
                                                "visit": breaker_visit,
                                                "revision": card.revision,
                                                "decision": "rework",
                                                "grant_reworks": 1,
                                                "feedback": note,
                                            }),
                                        );
                                    }
                                },
                            )
                            .disabled(pending_action),
                        );
                        gate_actions = gate_actions.child(
                            compact_action(
                                "Approve",
                                Variant::Secondary,
                                move |_| {
                                    if let Some(card) = ui.current_card() {
                                        dispatch(
                                            ui,
                                            "workflow.decide",
                                            json!({
                                                "run_id": approve_run_id,
                                                "visit": breaker_visit,
                                                "revision": card.revision,
                                                "decision": "approve",
                                            }),
                                        );
                                    }
                                },
                            )
                            .disabled(pending_action),
                        );
                        gate_actions = gate_actions.child(
                            compact_action("···", Variant::Quiet, move |_| {
                                breaker_menu_open.update(|v| *v = !*v)
                            })
                            .disabled(pending_action),
                        );
                        let breaker_bar = view()
                            .pl_2()
                            .py_1()
                            .gap_1()
                            .border_l(px(2.))
                            .border_color(ATTENTION)
                            .child(title_row)
                            .child(gate_actions)
                            .child(when(
                                move || breaker_menu_open.get(),
                                move || {
                                    let srid = stop_run_id.clone();
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            compact_action(
                                                "With note…",
                                                Variant::Quiet,
                                                move |_| {
                                                    breaker_menu_open.set(false);
                                                    rework_open.set(true);
                                                },
                                            )
                                            .disabled(pending_action),
                                        )
                                        .child(
                                            compact_action(
                                                move || {
                                                    if ui.is_method_pending("workflow.stop") {
                                                        "Stopping…"
                                                    } else {
                                                        "Stop"
                                                    }
                                                },
                                                Variant::Quiet,
                                                move |_| {
                                                    breaker_menu_open.set(false);
                                                    dispatch(
                                                        ui,
                                                        "workflow.stop",
                                                        json!({"run_id": srid}),
                                                    );
                                                },
                                            )
                                            .disabled(pending_action),
                                        )
                                },
                            ));
                        body = body.child(breaker_bar);
                    }

                    // Flat on-demand Step Detail Drawer (mutually exclusive with #216 Proof Log Drawer).
                    let drawer_run = run.clone();
                    let drawer_card_id = card_id.clone();
                    let drawer_card_delivery_none = card_delivery_none;
                    body = body.child(dynamic(move || {
                        let Some(super::TaskDisclosureKey::WorkflowStep {
                            run_id: open_rid,
                            step_id: open_sid,
                        }) = disclosure.active()
                        else {
                            return view().into_element();
                        };
                        if open_rid != drawer_run.id {
                            return view().into_element();
                        }
                        let Some(step_def) = drawer_run.definition.steps.get(&open_sid) else {
                            return view().into_element();
                        };
                        let step_title = step_badge_label(&open_sid, step_def);
                        let last_hist = drawer_run
                            .history
                            .iter()
                            .rev()
                            .find(|h| h["step"].as_str() == Some(open_sid.as_str()));
                        let dur_str = last_hist
                            .and_then(|h| h["duration_ms"].as_u64())
                            .map(crate::components::activity::compact_duration)
                            .unwrap_or_default();
                        let can_replay = matches!(
                            drawer_run.state.as_str(),
                            "failed" | "blocked" | "waiting_approval" | "stale" | "cancelled"
                        ) && !(matches!(step_def, WorkflowStep::Deliver { .. })
                            && !drawer_card_delivery_none);
                        let needs_confirm = matches!(
                            step_def,
                            WorkflowStep::Notify { .. }
                                | WorkflowStep::BotPost { .. }
                                | WorkflowStep::BotAsk { .. }
                        );
                        let confirming = can_replay
                            && replay_confirm_step
                                .get()
                                .is_some_and(|(r, s)| r == drawer_run.id && s == open_sid);

                        let mut drawer = disclosure_drawer(step_title.clone()).on_close(move |_| {
                            replay_confirm_step.set(None);
                            disclosure.close();
                        });
                        if !dur_str.is_empty() {
                            drawer = drawer.header_meta(
                                text(dur_str)
                                    .text_size(px(11.5))
                                    .font_family(MONO_FONT)
                                    .text_color(MUTED),
                            );
                        }
                        if can_replay && !confirming {
                            let r_rid = drawer_run.id.clone();
                            let r_sid = open_sid.clone();
                            drawer = drawer.action(
                                compact_action(
                                    move || {
                                        if ui.is_method_pending("workflow.replay") {
                                            "Replaying…"
                                        } else {
                                            "Replay"
                                        }
                                    },
                                    Variant::Quiet,
                                    move |_| {
                                        if needs_confirm {
                                            replay_confirm_step
                                                .set(Some((r_rid.clone(), r_sid.clone())));
                                        } else if let Some(card) = ui.current_card() {
                                            dispatch(
                                                ui,
                                                "workflow.replay",
                                                json!({
                                                    "run_id": r_rid,
                                                    "step_id": r_sid,
                                                    "revision": card.revision,
                                                }),
                                            );
                                        }
                                    },
                                )
                                .disabled(pending_action),
                            );
                        }
                        if confirming {
                            let c_rid = drawer_run.id.clone();
                            let c_sid = open_sid.clone();
                            drawer = drawer.child(inline_confirm(
                                format!("Replay {step_title}?"),
                                "Confirm replay",
                                Tone::Attention,
                                move |_| {
                                    replay_confirm_step.set(None);
                                    if let Some(card) = ui.current_card() {
                                        dispatch(
                                            ui,
                                            "workflow.replay",
                                            json!({
                                                "run_id": c_rid,
                                                "step_id": c_sid,
                                                "revision": card.revision,
                                                "confirm_side_effects": true,
                                            }),
                                        );
                                    }
                                },
                                move |_| replay_confirm_step.set(None),
                            ));
                        }

                        // Condition branch decision row.
                        if let Some(bd) = last_hist.and_then(|h| h.get("branch_decision"))
                            && bd.is_object()
                        {
                            let ptr = bd["pointer"].as_str().unwrap_or("");
                            let val = bd["actual"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| bd["actual"].to_string());
                            let chosen = bd["chosen"].as_str().unwrap_or("");
                            drawer = drawer.child(
                                text(format!("{ptr} · {val} → {chosen}"))
                                    .text_size(px(11.5))
                                    .font_family(MONO_FONT)
                                    .text_color(MUTED),
                            );
                        }

                        // Parallel branch summary rows (no dead Conversation links; links to Review Draft).
                        if let Some(branches_obj) = drawer_run
                            .outputs
                            .get(&open_sid)
                            .and_then(|o| o.get("branches"))
                            .and_then(serde_json::Value::as_object)
                            .or_else(|| {
                                (drawer_run.inputs["parallel_state"]["step"].as_str()
                                    == Some(open_sid.as_str()))
                                .then(|| {
                                    drawer_run.inputs["parallel_state"]["branches"].as_object()
                                })
                                .flatten()
                            })
                        {
                            for (bid, bval) in branches_obj {
                                let bst = bval["status"].as_str().unwrap_or("pending");
                                let bverdict = bval["verdict"].as_str().unwrap_or(bst);
                                let bblockers = bval["blocker_count"].as_u64().unwrap_or(0);
                                let bnits = bval["nit_count"].as_u64().unwrap_or(0);
                                let bdur = bval["duration_ms"]
                                    .as_u64()
                                    .map(crate::components::activity::compact_duration)
                                    .unwrap_or_default();
                                let (icon_ch, icon_col) = match bst {
                                    "completed" if bblockers > 0 || bverdict == "request_changes" => {
                                        ("!", DANGER)
                                    }
                                    "completed" => ("✓", SUCCESS),
                                    "running" => ("●", ACCENT),
                                    "failed" | "timed_out" => ("×", DANGER),
                                    _ => ("○", MUTED),
                                };
                                let mut row = view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                text(icon_ch)
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(icon_col),
                                            )
                                            .child(
                                                text(bid.clone())
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT),
                                            )
                                            .child(
                                                text(format!(
                                                    "{bverdict} · {bblockers}B {bnits}N"
                                                ))
                                                .text_size(px(11.5))
                                                .text_color(MUTED),
                                            ),
                                    );
                                let mut row_right = view().flex_row().items_center().gap_2();
                                if !bdur.is_empty() {
                                    row_right = row_right.child(
                                        text(bdur)
                                            .text_size(px(11.5))
                                            .font_family(MONO_FONT)
                                            .text_color(MUTED),
                                    );
                                }
                                if bblockers > 0 || bnits > 0 {
                                    let cid_open = drawer_card_id.clone();
                                    row_right = row_right.child(compact_action(
                                        "Review draft ↗",
                                        Variant::Quiet,
                                        move |_| {
                                            let _ =
                                                ui.files.workbench_notes_drawer_open.try_set(true);
                                            crate::review::open_card(ui, &cid_open);
                                        },
                                    ));
                                }
                                row = row.child(row_right);
                                drawer = drawer.child(row);
                            }
                        }

                        // Compact `$CANBAN_OUTPUT` scalar table + icon-only Copy button.
                        if let Some(out_obj) = drawer_run
                            .outputs
                            .get(&open_sid)
                            .and_then(serde_json::Value::as_object)
                        {
                            let mut kv_lines = Vec::new();
                            for (k, v) in out_obj {
                                if matches!(k.as_str(), "branches" | "findings") {
                                    continue;
                                }
                                let vs = v
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| v.to_string());
                                kv_lines.push((k.clone(), vs));
                            }
                            if !kv_lines.is_empty() {
                                let copy_text = kv_lines
                                    .iter()
                                    .map(|(k, v)| format!("{k}={v}"))
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                let mut out_sec = view()
                                    .pt_1()
                                    .gap_1()
                                    .border_t_1()
                                    .border_color(BORDER_SUBTLE)
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                text("OUTPUT")
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(MUTED),
                                            )
                                            .child(copy_icon_button(
                                                "Copy output",
                                                "Copy output",
                                                22.0,
                                                12.0,
                                                INSET,
                                                Placement::Top,
                                                move || {
                                                    if !copy_text.is_empty() {
                                                        super::copy_text(ui, copy_text.clone());
                                                    }
                                                },
                                            )),
                                    );
                                for (k, v) in kv_lines.into_iter().take(8) {
                                    out_sec = out_sec.child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                text(k)
                                                    .text_size(px(11.5))
                                                    .font_family(MONO_FONT)
                                                    .text_color(MUTED),
                                            )
                                            .child(
                                                text(v)
                                                    .text_size(px(11.5))
                                                    .font_family(MONO_FONT)
                                                    .text_color(TEXT),
                                            ),
                                    );
                                }
                                drawer = drawer.child(out_sec);
                            }
                        }

                        drawer.into_element()
                    }));

                    if let Some((ref batch, idx, total, ref actor)) = active_batch {
                        let nums = batch
                            .items
                            .iter()
                            .filter(|i| !i.evicted)
                            .map(|i| format!("#{}", i.card_number))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let mut msg = match batch.state.as_str() {
                            "integrating" => {
                                format!("Integrating batch ({idx} of {total}: {nums})")
                            }
                            "testing" => {
                                let cmd = batch.test_command.as_deref().unwrap_or("batch tests");
                                format!("Running `{cmd}` for batch ({idx} of {total}: {nums})")
                            }
                            "queued" if actor != "Task Agent" => format!(
                                "Batch queued for {actor} ({idx} of {total}: {nums})"
                            ),
                            "queued" => format!("Batch queued ({idx} of {total}: {nums})"),
                            "running" if actor != "Task Agent" => {
                                format!("{actor} resolving batch ({idx} of {total}: {nums})")
                            }
                            "running" => format!("Resolving batch ({idx} of {total}: {nums})"),
                            _ => format!("Merge batch ({idx} of {total}: {nums})"),
                        };
                        if batch.failure_kind.as_deref() == Some("conflict")
                            && let Some(num) = batch.conflict_card_number
                        {
                            msg.push_str(&format!(" · Card #{num} conflict"));
                            if !batch.conflict_files.is_empty() {
                                msg.push_str(&format!(": {}", batch.conflict_files.join(", ")));
                            }
                        } else if batch.failure_kind.as_deref() == Some("test_failure") {
                            msg.push_str(" · Test command failed");
                        }
                        let tone = if batch.failure_kind.is_some() {
                            Tone::Attention
                        } else {
                            Tone::Info
                        };
                        body = body.child(notice(msg, tone));
                    }

                    if run.state == "waiting_delivery" {
                        if let Some(pause_reason) = run.queue_pause_reason() {
                            body = body.child(notice(pause_reason.to_owned(), Tone::Attention));
                        } else if let Some(q) = &queue_info
                            && q.pos > 1
                            && let Some(head_pause) = &q.head_pause
                        {
                            body = body.child(notice(head_pause.clone(), Tone::Attention));
                        }
                    } else if (matches!(
                        run.state.as_str(),
                        "waiting_approval" | "stale" | "failed" | "blocked"
                    ) || deliver_retryable
                        || agent_retryable)
                        && card_reason.is_none()
                        && let Some(reason) = run
                            .error
                            .clone()
                            .filter(|r| !r.trim().is_empty())
                            .or_else(|| active_agent_error.clone().filter(|r| !r.trim().is_empty()))
                    {
                        let notice_tone = if run.state == "failed" {
                            Tone::Danger
                        } else {
                            Tone::Attention
                        };
                        body = body.child(notice(reason, notice_tone));
                    }

                    if run.state == "waiting_approval" || run.state == "stale" {
                        let id = run.id.clone();
                        let visit = run.visit;
                        body = body.child(when(
                            move || rework_open.get(),
                            move || {
                                let id = id.clone();
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        field(
                                            rework_text,
                                            "Rework instructions for the Agent (optional)…",
                                        )
                                        .flex_1(),
                                    )
                                    .child(compact_action(
                                        "Send rework",
                                        Variant::Primary,
                                        move |_| {
                                            if let Some(card) = ui.current_card() {
                                                let note = rework_text.get_untracked();
                                                rework_open.set(false);
                                                rework_text.set(String::new());
                                                dispatch(
                                                    ui,
                                                    "workflow.decide",
                                                    json!({"run_id":id,"visit":visit,"revision":card.revision,"decision":"rework","feedback":note}),
                                                );
                                            }
                                        },
                                    ))
                            },
                        ));
                    }
                    body.into_element()
                })
                .collect::<Vec<_>>(),
        )
        .into_element()
    })
}
