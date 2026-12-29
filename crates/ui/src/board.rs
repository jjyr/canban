//! Board composition with native whole-Card dragging and durable placement.
pub mod activity;
mod columns;
mod drag;
mod model;
mod transitions;
use crate::presenter::*;
use canban_ui_kit::*;
use nsh_core::prelude::*;
pub type DropHandler = std::rc::Rc<dyn Fn(Drop)>;
/// One placement intent, shared by production and fixture hosts.
#[derive(Clone, Debug)]
pub struct Drop {
    pub card_id: String,
    pub revision: u64,
    pub stage: String,
    pub before_card_id: Option<String>,
}
pub fn chrome_bar(ui: Ui) -> impl IntoElement {
    let project = computed(move || ui.current_project());
    let project_controls = when(
        move || project.get().is_some(),
        move || {
            view()
                .flex_row()
                .items_center()
                .gap_0p5()
                .flex_shrink_0()
                .window_drag(false)
                .child(chrome_indicator_button(
                    Icon::GitHub,
                    move || {
                        if let Some(p) = project.get() {
                            if let Some(g) = &p.github {
                                if g.paused {
                                    format!("GitHub · {} (paused)", g.repository)
                                } else {
                                    format!("GitHub · Connected to {}", g.repository)
                                }
                            } else if let Some(d) = &p.detected_github {
                                format!("GitHub · Detected {} (not linked)", d.repository)
                            } else {
                                "GitHub repository & synchronization".into()
                            }
                        } else {
                            "GitHub repository & synchronization".into()
                        }
                    },
                    move || {
                        project
                            .get()
                            .and_then(|p| p.github)
                            .is_some_and(|g| !g.paused)
                    },
                    move |_| ui.navigate("github-repository"),
                ))
                .child(when(
                    move || project.get().is_some_and(|p| p.github.is_some()),
                    move || {
                        let gh_project = computed(move || {
                            project.get().filter(|p| p.github.is_some()).map(|p| p.id)
                        });
                        dynamic(move || {
                            if let Some(pid) = gh_project.get() {
                                crate::github::sync_button(ui, pid).into_element()
                            } else {
                                view().into_element()
                            }
                        })
                    },
                ))
        },
    );
    view()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .pl_1()
        .window_drag(true)
        .child(activity::strip(ui, project_controls))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .window_drag(false)
                .child(when(
                    move || project.get().is_some() && !ui.narrow.get(),
                    move || {
                        compact_action("Workflows", Variant::Quiet, move |_| {
                            ui.navigate("workflows")
                        })
                    },
                ))
                .child(when(
                    move || !ui.narrow.get(),
                    move || {
                        compact_action(
                            move || {
                                let _ = ui.draft_submit.draft_epoch.get();
                                let count = ui.drafts.with(|all| {
                                    all.iter()
                                        .filter(|(key, draft)| draft.has_content(key))
                                        .count()
                                });
                                if count == 0 {
                                    "Drafts".into()
                                } else {
                                    format!("Drafts ({count})")
                                }
                            },
                            Variant::Secondary,
                            move |_| ui.navigate("drafts"),
                        )
                    },
                ))
                .child(when(
                    move || project.get().is_some(),
                    move || {
                        let disclosure = canban_ui_kit::DisclosureState::<u8>::new();
                        let key = 1u8;
                        let trigger_model = computed(move || {
                            let pid = ui.project.get();
                            if pid.is_empty() {
                                return None;
                            }
                            let narrow = ui.narrow.get();
                            ui.snapshot.with(|snap| {
                                let ap = crate::autopilot::autopilot_for_project(snap, &pid);
                                let status =
                                    ap.map_or(canban_types::AutopilotStatus::Off, |a| a.status);
                                let reason = ap.and_then(|a| a.pause_reason);
                                let rev = ap.map(|a| a.revision);
                                let pill_str = ap
                                    .map(|a| {
                                        crate::autopilot::autopilot_compact_pill_label(
                                            a, snap, narrow,
                                        )
                                    })
                                    .unwrap_or_default();
                                Some((pid, status, reason, rev, pill_str))
                            })
                        });
                        nsh_base::popover()
                            .open(move || Some(disclosure.is_open(&key)))
                            .placement(Placement::Bottom)
                            .align(Align::End)
                            .offset(px(6.))
                            .margin(px(8.))
                            .popup_class(motion::POPUP_CLASS)
                            .popup_starting_class(motion::POPUP_STARTING_CLASS)
                            .popup_ending_class(motion::POPUP_ENDING_CLASS)
                            .on_open_change(move |e: &nsh_base::PopoverEvent| {
                                if let nsh_base::PopoverEvent::OpenChange(false, _) = e {
                                    disclosure.close();
                                }
                            })
                            .trigger(view().child(dynamic(move || {
                                let Some((pid, status, reason, rev, pill_str)) =
                                    trigger_model.get()
                                else {
                                    return view().into_element();
                                };
                                if status == canban_types::AutopilotStatus::Off {
                                    let pid_start = pid.clone();
                                    let pid_dis = pid.clone();
                                    canban_ui_kit::split_action_button(
                                        "Autopilot",
                                        Variant::Secondary,
                                        move |_| {
                                            crate::autopilot::dispatch_autopilot_start(
                                                ui,
                                                pid_start.clone(),
                                                None,
                                                None,
                                                None,
                                                rev,
                                            );
                                        },
                                    )
                                    .compact()
                                    .icon(Icon::Agent)
                                    .disabled(move || {
                                        crate::autopilot::is_autopilot_pending(ui, &pid_dis)
                                    })
                                    .menu("Configure Autopilot", move |_| {
                                        disclosure.toggle(key);
                                    })
                                    .menu_expanded(move || Some(disclosure.is_open(&key)))
                                    .chevron_icon()
                                    .into_element()
                                } else {
                                    let tone = crate::autopilot::autopilot_tone(status, reason);
                                    let fg = crate::autopilot::autopilot_fg(tone);
                                    press_target()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .h(px(28.))
                                        .px_2p5()
                                        .rounded(px(canban_ui_kit::tokens::RADIUS))
                                        .bg(canban_ui_kit::tokens::SURFACE)
                                        .hover(|s| s.bg(canban_ui_kit::tokens::CARD_HOVER))
                                        .on_press(move |_: &()| disclosure.toggle(key))
                                        .child(canban_ui_kit::status_dot(fg))
                                        .child(
                                            text(pill_str)
                                                .font_family(canban_ui_kit::tokens::MONO_FONT)
                                                .text_size(px(canban_ui_kit::tokens::CAPTION_SIZE))
                                                .text_color(canban_ui_kit::tokens::TEXT)
                                                .tabular_nums(),
                                        )
                                        .into_element()
                                }
                            })))
                            .child(when(
                                move || disclosure.is_open(&key),
                                move || {
                                    let pid = ui.project.get_untracked();
                                    panel().bg(canban_ui_kit::tokens::ELEVATED).p_3().child(
                                        crate::autopilot::autopilot_control_body(
                                            ui,
                                            pid,
                                            false,
                                            move || disclosure.close(),
                                            move |tid| crate::chats::state::open_thread(ui, tid),
                                        ),
                                    )
                                },
                            ))
                    },
                ))
                .child(when(
                    move || project.get().is_some(),
                    move || compact_action("+ Add Card", Variant::Primary, move |_| ui.new_card()),
                ))
                .child(when(
                    move || project.get().is_some(),
                    move || {
                        let anchor = element_ref();
                        chrome_button(Icon::More, "Project actions", move |_| {
                            use nsh_core::element::desktop::{MenuItem, popup_menu_at};
                            ui.spawn(async move {
                                if let Some(bounds) = anchor.measure().await {
                                    popup_menu_at(
                                        vec![
                                            MenuItem::new("Workflows…").on_select(move || {
                                                ui.workflows.section.set("workflows".into());
                                                ui.navigate("workflows");
                                            }),
                                            MenuItem::new("Scheduled Tasks…").on_select(
                                                move || {
                                                    crate::workflows::open_schedules(ui, None);
                                                },
                                            ),
                                            MenuItem::new("Drafts…")
                                                .on_select(move || ui.navigate("drafts")),
                                            MenuItem::new("Archived Cards")
                                                .on_select(move || crate::archive::open_cards(ui)),
                                            MenuItem::new("Work location…")
                                                .on_select(move || ui.navigate("project-location")),
                                            MenuItem::new("GitHub repository…").on_select(
                                                move || ui.navigate("github-repository"),
                                            ),
                                            MenuItem::separator(),
                                            MenuItem::new("New Managed Branch Worktree…")
                                                .on_select(move || {
                                                    ui.overlays
                                                        .worktree_modal
                                                        .set(Some(ui.project.get_untracked()));
                                                }),
                                            MenuItem::separator(),
                                            MenuItem::new("Switch Project…")
                                                .on_select(move || ui.show_search(true)),
                                            MenuItem::new("New Project…")
                                                .on_select(move || ui.navigate("new-project")),
                                            MenuItem::separator(),
                                            MenuItem::new("Archive Project…").on_select(
                                                move || {
                                                    let pid = ui.project.get_untracked();
                                                    if !pid.is_empty() {
                                                        ui.overlays
                                                            .project_archive_confirm
                                                            .set(Some(pid));
                                                    }
                                                },
                                            ),
                                        ],
                                        point(
                                            bounds.page.x,
                                            bounds.page.y + bounds.frame.size.height,
                                        ),
                                    )
                                    .await;
                                }
                            });
                        })
                        .element_ref(&anchor)
                    },
                )),
        )
}

pub fn screen(ui: Ui) -> impl IntoElement {
    let project = computed(move || {
        ui.current_project()
            .map(|project| (project.id, project.workflow.stages))
    });
    view()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .p_4()
        .gap_3()
        .child(crate::github::filters::toolbar(ui))
        .child({
            let paused_banner = computed(move || {
                let (project_id, _) = project.get()?;
                ui.snapshot.with(|snap| {
                    let ap = crate::autopilot::autopilot_for_project(snap, &project_id)?;
                    if ap.status != canban_types::AutopilotStatus::Paused || ap.pause_acknowledged {
                        return None;
                    }
                    let tone = crate::autopilot::autopilot_tone(ap.status, ap.pause_reason);
                    let reason_label = ap.pause_reason.map(|r| r.label()).unwrap_or("Paused");
                    let banner_text = match ap.pause_summary.as_deref() {
                        Some(sum) if !sum.is_empty() => format!("Autopilot paused · {sum}"),
                        _ => format!("Autopilot paused · {reason_label}"),
                    };
                    Some((
                        ap.project_id.clone(),
                        ap.thread_id.clone(),
                        ap.revision,
                        tone,
                        banner_text,
                    ))
                })
            });
            dynamic(move || {
                let Some((pid, tid_inspect, rev, tone, banner_text)) = paused_banner.get() else {
                    return view().into_element();
                };
                let fg = crate::autopilot::autopilot_fg(tone);
                let pid_resume = pid.clone();
                let pid_dis_resume = pid.clone();
                let pid_dis_dismiss = pid.clone();
                let pid_dismiss = pid;
                canban_ui_kit::accent_rail_row(tone)
                    .tinted()
                    .padding(10., 6.)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .min_w(px(0.))
                            .child(canban_ui_kit::status_dot(fg))
                            .child(
                                canban_ui_kit::label(banner_text)
                                    .text_size(px(canban_ui_kit::tokens::CAPTION_SIZE))
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate(),
                            ),
                    )
                    .trailing(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(compact_action("Inspect ↗", Variant::Quiet, move |_| {
                                crate::chats::state::open_thread(ui, tid_inspect.clone());
                            }))
                            .child(
                                compact_action("Resume", Variant::Primary, move |_| {
                                    crate::autopilot::dispatch_autopilot_action(
                                        ui,
                                        "autopilot.resume",
                                        pid_resume.clone(),
                                        Some(rev),
                                    );
                                })
                                .disabled(move || {
                                    crate::autopilot::is_autopilot_pending(ui, &pid_dis_resume)
                                }),
                            )
                            .child(chrome_button_disabled(
                                Icon::Close,
                                "Dismiss",
                                move || {
                                    crate::autopilot::is_autopilot_pending(ui, &pid_dis_dismiss)
                                },
                                move |_| {
                                    crate::autopilot::dispatch_autopilot_acknowledge_pause(
                                        ui,
                                        pid_dismiss.clone(),
                                        rev,
                                    );
                                },
                            )),
                    )
                    .into_element()
            })
        })
        .child(dynamic(move || {
            let Some((project_id, stages)) = project.get() else {
                if !ui.snapshot_ready.get() {
                    return canban_ui_kit::loading_panel(
                        "Loading workspace…",
                        "Connecting to your Projects and Cards.",
                    )
                    .into_element();
                }
                let runtimes = ui.chats.acp_runtimes.get();
                let profiles = ui.runtimes.get();
                let acp_ok = crate::chats::state::has_available_acp_runtime(&runtimes, &profiles);
                return view()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .items_center()
                    .justify_center()
                    .gap_4()
                    .child(
                        label("No Projects")
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(15.)),
                    )
                    .child(compact_action(
                        "+ New Project",
                        Variant::Primary,
                        move |_| ui.navigate("new-project"),
                    ))
                    .children((!acp_ok).then(|| {
                        view()
                            .w_full()
                            .max_w(px(420.))
                            .mt_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(canban_ui_kit::tokens::BORDER)
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(status_dot(canban_ui_kit::tokens::ATTENTION))
                                    .child(
                                        label("Agent Runtime")
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_size(px(12.5)),
                                    )
                                    .child(muted("None detected").text_size(px(12.))),
                            )
                            .child(compact_action(
                                "Agent Runtimes",
                                Variant::Secondary,
                                move |_| ui.open_settings_section("agents"),
                            ))
                    }))
                    .into_element();
            };
            untracked(|| {
                let width = signal(0f32);
                let compact = compact_mode(ui, width, stages.len());
                let state = drag::BoardDrag::new(ui, project_id, &stages, compact);
                let focus = focus_stage(ui, &stages);
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .gap_3()
                    .relative()
                    .element_ref(&state.root)
                    .on_layout(move |b: &Bounds<Points>| {
                        width.set(b.size.width.0);
                        state.dirty()
                    })
                    .child(when(move || compact.get(), {
                        let stages = stages.clone();
                        move || stage_tabs(ui, state, stages.clone(), focus)
                    }))
                    .child(
                        scroll()
                            .horizontal()
                            .element_ref(&state.horizontal)
                            .flex_1()
                            .min_h(px(0.))
                            .on_scroll(move |e: &ScrollEvent| state.horizontal_scroll(e.offset.x.0))
                            .child(
                                view()
                                    .flex_row()
                                    .gap_3()
                                    .pr_2()
                                    .min_h(px(0.))
                                    .flex_1()
                                    .on_layout(move |b: &Bounds<Points>| {
                                        state.content_width(b.size.width.0)
                                    })
                                    .child({
                                        let visible_stages = computed(move || {
                                            let is_compact = compact.get();
                                            if is_compact {
                                                let focused = focus.get();
                                                (
                                                    true,
                                                    stages
                                                        .iter()
                                                        .filter(|s| s.id == focused)
                                                        .cloned()
                                                        .collect::<Vec<_>>(),
                                                )
                                            } else {
                                                (false, stages.clone())
                                            }
                                        });
                                        dynamic(move || {
                                            let (compact, shown) = visible_stages.get();
                                            untracked(|| {
                                                state.retain(
                                                    &shown
                                                        .iter()
                                                        .map(|s| s.id.clone())
                                                        .collect::<Vec<_>>(),
                                                );
                                                view()
                                                    .flex_row()
                                                    .gap_3()
                                                    .flex_1()
                                                    .min_h(px(0.))
                                                    .children(
                                                        shown
                                                            .into_iter()
                                                            .map(|stage| {
                                                                columns::column(
                                                                    ui, state, stage, compact,
                                                                )
                                                                .into_element()
                                                            })
                                                            .collect::<Vec<_>>(),
                                                    )
                                                    .into_element()
                                            })
                                        })
                                    }),
                            ),
                    )
                    .child(state.overlay())
                    .into_element()
            })
        }))
}

/// With the Card pane open beside the Board and too little room for every
/// column, show one stage at a time (stage tabs) instead of clipped columns.
fn compact_mode(ui: Ui, width: Signal<f32>, stages: usize) -> Memo<bool> {
    computed(move || {
        let page = ui.page.get();
        let pane = page == "card"
            && !ui.card.get().is_empty()
            && !ui.narrow.get()
            && !ui.card_standalone.get();
        let needed =
            stages as f32 * columns::COLUMN_MIN + stages.saturating_sub(1) as f32 * 12. + 8.;
        let width = width.get();
        pane && stages > 1 && width > 0. && width < needed
    })
}

/// The compact stage follows the opened Card; tabs can switch it explicitly.
fn focus_stage(ui: Ui, stages: &[canban_types::Stage]) -> Signal<String> {
    let first = stages.first().map(|s| s.id.clone()).unwrap_or_default();
    let ids: Vec<_> = stages.iter().map(|s| s.id.clone()).collect();
    let focus = signal(first);
    effect(move || {
        let id = ui.card.get();
        let stage = ui
            .index
            .with_untracked(|idx| idx.cards.get(&id).map(|c| c.stage.clone()));
        if let Some(stage) = stage.filter(|s| ids.contains(s)) {
            focus.set(stage);
        }
    });
    focus
}

fn stage_tabs(
    ui: Ui,
    state: drag::BoardDrag,
    stages: Vec<canban_types::Stage>,
    focus: Signal<String>,
) -> impl IntoElement {
    let tab_counts = computed(move || {
        let cards = state.cards.get();
        let pid = ui.project.get();
        ui.index.with(|idx| {
            stages
                .iter()
                .map(|stage| {
                    let visible = cards.iter().filter(|c| c.stage == stage.id).count();
                    let total = idx
                        .cards
                        .values()
                        .filter(|c| c.project_id == pid && c.active() && c.stage == stage.id)
                        .count();
                    let title = if visible == total {
                        format!("{} {visible}", stage.name)
                    } else {
                        format!("{} {visible} / {total}", stage.name)
                    };
                    (stage.id.clone(), title)
                })
                .collect::<Vec<_>>()
        })
    });
    dynamic(move || {
        let items = tab_counts.get();
        segmented().children(
            items
                .into_iter()
                .map(|(id, title)| {
                    let selected = id.clone();
                    compact_segment(
                        title,
                        None,
                        move || focus.get() == selected,
                        move |_| focus.set(id.clone()),
                    )
                    .into_element()
                })
                .collect::<Vec<_>>(),
        )
    })
}
