//! Desktop Chats composer, attachment/paste/drop handling, slash commands, queue bar,
//! session token usage indicator, and ACP runtime/model/effort/orchestrator selectors.
//!
//! Owns interactive prompt composition (`composer`) and reusable ACP runtime/model/effort
//! picker primitives (`acp_agent_selector_list`, `acp_model_combobox`, `acp_effort_selector`,
//! `acp_orchestrator_sections`) shared with `bot_drawer`.
use super::state::{
    self, AcpChoiceOption, AcpRuntimeEntry, AcpRuntimesState, ChatImageAttachment,
    QueuedChatMessage,
};
use super::view::FEED_MAX_WIDTH;
use crate::presenter::Ui;
use canban_types::{OrchestratorConfig, ResolvedSessionConfig};
use canban_ui_kit::{markdown::MarkdownInput, tokens::*, *};
use nsh_core::prelude::*;

#[derive(Clone, PartialEq, Eq)]
struct ComposerModelPicker {
    host_id: String,
    thread_id: String,
    session: ResolvedSessionConfig,
    bot_default_label: String,
    pill_label: String,
}

#[derive(Clone, PartialEq, Eq)]
struct ComposerFooterModel {
    thread_id: String,
    host_id: String,
    host_name: String,
    host_offline: bool,
    bot_id: Option<String>,
    bot_enabled: bool,
    supports_image: bool,
    has_acp_runtime: bool,
    streaming: bool,
    stopping: bool,
    queued_stop: bool,
}

fn acp_runtime_icon(agent_id: &str) -> Icon {
    crate::runtimes::agent_icon(&agent_id.trim().to_ascii_lowercase())
}

fn build_composer_model_picker(ui: Ui) -> Option<ComposerModelPicker> {
    let thread_id = ui.chats.selected_thread.get();
    if thread_id.is_empty() {
        return None;
    }
    let hosts = ui.hosts.get();
    let host_id = ui.snapshot.with(|snap| {
        if let Some(b) = state::bot_for_thread(snap, &thread_id) {
            snap.host_of(&b.id).to_owned()
        } else {
            let th_host = snap.host_of(&thread_id);
            if !th_host.is_empty() {
                th_host.to_owned()
            } else {
                state::operating_host_id(&hosts, snap)
            }
        }
    });
    let runtimes = state::acp_runtimes_for_host(ui, &host_id);
    ui.snapshot.with(|snap| {
        let thread = snap.chat_threads.iter().find(|t| t.id == thread_id);
        if thread.is_some_and(|t| t.external_channel.is_some()) {
            return None;
        }
        let is_task_thread = state::card_for_thread(snap, &thread_id).is_some()
            || state::card_id_for_thread(snap, &thread_id).is_some();
        let bot = state::bot_for_thread(snap, &thread_id);
        if thread.is_none() && bot.is_none() && !is_task_thread {
            return None;
        }

        let resolved_thread_id = thread
            .map(|t| t.id.clone())
            .unwrap_or_else(|| thread_id.clone());
        let session = state::resolve_ui_session_config(thread, bot.as_ref(), &runtimes);
        let pill_label = state::format_session_pill_label(&session, &runtimes);
        let bot_default_label = state::format_session_default_model_label(&session, &runtimes);

        Some(ComposerModelPicker {
            host_id,
            thread_id: resolved_thread_id,
            session,
            bot_default_label,
            pill_label,
        })
    })
}

fn acp_runtime_dropdown_pill(
    ui: Ui,
    picker: Memo<Option<ComposerModelPicker>>,
) -> impl IntoElement {
    let popovers = ui.chats.popovers.composer_popover;
    let trigger = press_target()
        .h(px(28.))
        .px_2()
        .rounded(px(RADIUS_MD))
        .bg(INSET)
        .hover(|s| s.bg(SELECTED))
        .flex_row()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .child(dynamic(move || {
            let agent_id = picker.with(|p| {
                p.as_ref()
                    .map(|m| m.session.agent.clone())
                    .unwrap_or_default()
            });
            icon_tinted(acp_runtime_icon(&agent_id), MUTED)
                .w(px(12.5))
                .h(px(12.5))
                .flex_shrink_0()
                .into_element()
        }))
        .child(
            text(move || {
                picker.with(|p| p.as_ref().map(|m| m.pill_label.clone()).unwrap_or_default())
            })
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(TEXT)
            .truncate()
            .max_w(px(280.)),
        )
        .child(
            icon_tinted(Icon::ChevronDown, MUTED)
                .w(px(11.))
                .h(px(11.))
                .flex_shrink_0(),
        );

    let sub_menu_open = signal(false);
    nsh_base::popover()
        .open(move || Some(popovers.is_open(&state::ComposerPopover::Runtime)))
        .close_on_press_outside(move || !sub_menu_open.get())
        .placement(Placement::Top)
        .align(Align::Start)
        .offset(px(6.))
        .margin(px(8.))
        .popup_class(motion::POPUP_CLASS)
        .popup_starting_class(motion::POPUP_STARTING_CLASS)
        .popup_ending_class(motion::POPUP_ENDING_CLASS)
        .on_open_change(move |e: &nsh_base::PopoverEvent| {
            if let nsh_base::PopoverEvent::OpenChange(next, _) = e {
                if !*next {
                    sub_menu_open.set(false);
                    popovers.close_if(&state::ComposerPopover::Runtime);
                } else {
                    popovers.open(state::ComposerPopover::Runtime);
                    if let Some(host_id) =
                        picker.with_untracked(|p| p.as_ref().map(|m| m.host_id.clone()))
                    {
                        state::refresh_acp_runtimes_for_host(ui, &host_id);
                    }
                }
            }
        })
        .trigger(trigger)
        .child(when(
            move || popovers.is_open(&state::ComposerPopover::Runtime),
            move || acp_runtime_popover_body(ui, picker, popovers, sub_menu_open),
        ))
}

fn acp_runtime_popover_body(
    ui: Ui,
    picker: Memo<Option<ComposerModelPicker>>,
    popovers: DisclosureState<state::ComposerPopover>,
    sub_menu_open: Signal<bool>,
) -> impl IntoElement {
    on_key_with(
        "escape",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            popovers.close_if(&state::ComposerPopover::Runtime);
        },
    );

    let search_query = signal(String::new());
    let highlighted_idx = signal(0usize);
    #[derive(Clone, PartialEq)]
    struct ModelChoice {
        display: String,
        model_id: Option<String>,
        thread_id: String,
        selected: bool,
        keep_open: bool,
    }
    let filtered_choices: Memo<Vec<ModelChoice>> = computed(move || {
        let Some(p) = picker.get() else {
            return Vec::new();
        };
        let raw_rt = state::acp_runtimes_for_host(ui, &p.host_id);
        let rt_state = if raw_rt.loaded {
            raw_rt
        } else {
            AcpRuntimesState::fallback_preview()
        };
        let active_runtime = rt_state.runtime(&p.session.agent);
        let supports_orch = active_runtime.is_some_and(|r| r.supports_orchestrator);
        let models_list = active_runtime
            .map(state::acp_model_options_for_runtime)
            .unwrap_or_default();
        let q = search_query.get().trim().to_ascii_lowercase();
        let default_label = p.bot_default_label.clone();
        let default_matches = q.is_empty()
            || default_label.to_ascii_lowercase().contains(&q)
            || "default".contains(&q);
        let is_default_model = p.session.thread_model.is_none();
        let current_explicit = p
            .session
            .thread_model
            .as_deref()
            .map(|raw| normalize_selected_model_id(raw, &models_list).to_owned())
            .unwrap_or_default();

        let mut choices = Vec::new();
        if default_matches {
            let eff_default_model = p
                .session
                .bot_model
                .as_deref()
                .or_else(|| active_runtime.and_then(AcpRuntimeEntry::effective_default_model));
            let keep_open_for_default = (supports_orch
                && eff_default_model.is_some_and(state::is_any_orchestrator_model_id))
                || active_runtime.is_some_and(|rt| {
                    !supported_efforts_for_acp_model(rt, eff_default_model).is_empty()
                });
            choices.push(ModelChoice {
                display: default_label,
                model_id: None,
                thread_id: p.thread_id.clone(),
                selected: is_default_model,
                keep_open: keep_open_for_default,
            });
        }
        for m in &models_list {
            let display = if m.name.trim().is_empty() {
                m.id.clone()
            } else {
                m.name.clone()
            };
            if !q.is_empty()
                && !display.to_ascii_lowercase().contains(&q)
                && !m.id.to_ascii_lowercase().contains(&q)
            {
                continue;
            }
            let is_sel = !is_default_model && current_explicit.eq_ignore_ascii_case(&m.id);
            let keep_open = (supports_orch && state::is_any_orchestrator_model_id(&m.id))
                || active_runtime
                    .is_some_and(|rt| !supported_efforts_for_acp_model(rt, Some(&m.id)).is_empty());
            choices.push(ModelChoice {
                display,
                model_id: Some(m.id.clone()),
                thread_id: p.thread_id.clone(),
                selected: is_sel,
                keep_open,
            });
        }
        choices
    });
    effect(move || {
        let len = filtered_choices.with(Vec::len);
        let _ = search_query.get();
        let cur = highlighted_idx.get_untracked();
        if len == 0 {
            if cur != 0 {
                highlighted_idx.set(0);
            }
        } else if cur >= len {
            highlighted_idx.set(0);
        }
    });
    let apply_choice = move |choice: &ModelChoice| {
        if !choice.keep_open {
            popovers.close_if(&state::ComposerPopover::Runtime);
        }
        if !choice.selected {
            state::update_conversation(
                ui,
                choice.thread_id.clone(),
                None,
                None,
                None,
                Some(choice.model_id.clone()),
            );
        }
    };
    for (key, forward) in [("down", true), ("up", false)] {
        on_key_with(
            key,
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                repeat: true,
                ..Default::default()
            },
            move |_| {
                let len = filtered_choices.with_untracked(Vec::len);
                if len == 0 {
                    return;
                }
                let cur = highlighted_idx.get_untracked().min(len - 1);
                let next = if forward {
                    (cur + 1) % len
                } else {
                    (cur + len - 1) % len
                };
                highlighted_idx.set(next);
            },
        );
    }
    on_key_with(
        "enter",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            let choices = filtered_choices.get_untracked();
            if choices.is_empty() {
                return;
            }
            let idx = highlighted_idx.get_untracked().min(choices.len() - 1);
            if let Some(choice) = choices.get(idx) {
                apply_choice(choice);
            }
        },
    );
    let has_models = computed(move || {
        let Some(p) = picker.get() else {
            return false;
        };
        let raw_rt = state::acp_runtimes_for_host(ui, &p.host_id);
        let rt_state = if raw_rt.loaded {
            raw_rt
        } else {
            AcpRuntimesState::fallback_preview()
        };
        rt_state
            .runtime(&p.session.agent)
            .is_some_and(|r| !state::acp_model_options_for_runtime(r).is_empty())
    });

    view()
        .w(px(316.))
        .max_h(px(540.))
        .bg(ELEVATED)
        .border_1()
        .border_color(BORDER)
        .shadow_lg()
        .rounded(px(RADIUS))
        .overflow_hidden()
        .flex_col()
        // Top: compact horizontal segmented Engine selector
        .child(dynamic(move || {
            let Some(p) = picker.get() else {
                return view().into_element();
            };
            let raw_rt = state::acp_runtimes_for_host(ui, &p.host_id);
            let rt_state = if raw_rt.loaded {
                raw_rt
            } else {
                AcpRuntimesState::fallback_preview()
            };
            let entries: Vec<AcpRuntimeEntry> = if rt_state.runtimes.is_empty() {
                AcpRuntimesState::fallback_preview().runtimes
            } else {
                rt_state.runtimes.clone()
            };
            let mut seg_row = view()
                .flex_shrink_0()
                .px_2()
                .pt_2()
                .pb_1p5()
                .flex_row()
                .items_center()
                .gap_1();
            for rt in entries {
                let is_sel = rt.id.eq_ignore_ascii_case(&p.session.agent);
                let tid = p.thread_id.clone();
                let rid = rt.id.clone();
                let short_id = rt.id.clone();
                let tip = if rt.installed {
                    if rt.name.trim().is_empty() {
                        rt.id.clone()
                    } else {
                        rt.name.clone()
                    }
                } else {
                    let base = if rt.name.trim().is_empty() {
                        rt.id.clone()
                    } else {
                        rt.name.clone()
                    };
                    format!("{base} · Missing")
                };
                let installed = rt.installed;
                seg_row = seg_row.child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .tooltip(hint_tooltip(tip).placement(Placement::Top))
                        .child(
                            press_target()
                                .w_full()
                                .h(px(28.))
                                .px_1p5()
                                .rounded(px(RADIUS_MD))
                                .bg(if is_sel { SELECTED } else { INSET })
                                .hover(|s| s.bg(SELECTED))
                                .opacity(if installed || is_sel { 1.0 } else { 0.55 })
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap_1()
                                .on_press(move || {
                                    if is_sel {
                                        return;
                                    }
                                    search_query.set(String::new());
                                    state::update_conversation(
                                        ui,
                                        tid.clone(),
                                        None,
                                        None,
                                        Some(Some(rid.clone())),
                                        None,
                                    );
                                })
                                .child(
                                    icon_tinted(
                                        acp_runtime_icon(&rt.id),
                                        if is_sel { ACCENT } else { MUTED },
                                    )
                                    .w(px(12.5))
                                    .h(px(12.5))
                                    .flex_shrink_0(),
                                )
                                .child(
                                    label(short_id)
                                        .text_size(px(12.))
                                        .font_weight(if is_sel {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .truncate(),
                                )
                                .children((!installed).then(|| {
                                    view()
                                        .w(px(5.))
                                        .h(px(5.))
                                        .rounded_full()
                                        .bg(ATTENTION)
                                        .flex_shrink_0()
                                })),
                        ),
                );
            }
            seg_row.into_element()
        }))
        // Middle: MODEL section header + inline refresh button
        .child(dynamic(move || {
            let Some(p) = picker.get() else {
                return view().into_element();
            };
            let raw_rt = state::acp_runtimes_for_host(ui, &p.host_id);
            let is_loading = raw_rt.loading;
            let host_for_refresh = p.host_id.clone();
            view()
                .flex_shrink_0()
                .px_2p5()
                .pt_1p5()
                .pb_1()
                .border_t_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            muted("MODEL")
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .children(is_loading.then(|| muted("Refreshing…").text_size(px(10.5)))),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip("Refresh models").placement(Placement::Top))
                        .child(
                            press_target()
                                .w(px(22.))
                                .h(px(22.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .opacity(if is_loading { 0.45 } else { 1.0 })
                                .disabled(move || is_loading)
                                .accessibility_label("Refresh models")
                                .on_press(move || {
                                    state::force_refresh_acp_runtimes_for_host(
                                        ui,
                                        &host_for_refresh,
                                    );
                                })
                                .child(icon_tinted(Icon::Refresh, MUTED).w(px(12.5)).h(px(12.5))),
                        ),
                )
                .into_element()
        }))
        // Filter input (stably mounted while active engine has models)
        .child(when(
            move || has_models.get(),
            move || {
                view().flex_shrink_0().px_2().pb_1().child(
                    nsh_base::input()
                        .auto_focus(true)
                        .w_full()
                        .h(px(26.))
                        .px_2()
                        .rounded(px(RADIUS_SM))
                        .bg(INSET)
                        .border_1()
                        .border_color(BORDER)
                        .focus(|s| s.border_color(ACCENT))
                        .text_size(px(11.5))
                        .text_color(TEXT)
                        .placeholder("Filter models…")
                        .value(move || search_query.get())
                        .on_change(move |v: &str| {
                            search_query.set(v.to_owned());
                            highlighted_idx.set(0);
                        }),
                )
            },
        ))
        // Scrollable model list (natural height up to max_h; no flex_1 collapse)
        .child(scroll().w_full().max_h(px(210.)).child(dynamic(move || {
            let Some(p) = picker.get() else {
                return view().into_element();
            };
            let raw_rt = state::acp_runtimes_for_host(ui, &p.host_id);
            let is_loading = raw_rt.loading;
            let choices = filtered_choices.get();
            let active_idx = highlighted_idx.get();
            let q = search_query.get();

            let mut rows = view().w_full().px_1p5().pb_1p5().gap_0p5();
            for (idx, choice) in choices.iter().enumerate() {
                let choice_cb = choice.clone();
                let is_hi = idx == active_idx;
                rows = rows.child(dropdown_option_row_highlighted(
                    choice.display.clone(),
                    choice.selected,
                    is_hi,
                    move || apply_choice(&choice_cb),
                ));
            }

            if choices.is_empty() && is_loading {
                rows = rows.child(
                    view()
                        .px_2()
                        .py_1()
                        .child(muted("Loading models…").text_size(px(11.5))),
                );
            } else if choices.is_empty() && !q.trim().is_empty() {
                rows = rows.child(
                    view()
                        .px_2()
                        .py_1()
                        .child(muted("No matching models").text_size(px(11.5))),
                );
            }
            rows.into_element()
        })))
        // Bottom: EFFORT pills or Orchestrator Planner/Worker selectors (flat, no nested scroll)
        .child(dynamic(move || {
            let Some(p) = picker.get() else {
                return view().into_element();
            };
            let raw_rt = state::acp_runtimes_for_host(ui, &p.host_id);
            let rt_state = if raw_rt.loaded {
                raw_rt
            } else {
                AcpRuntimesState::fallback_preview()
            };
            let active_runtime = rt_state.runtime(&p.session.agent).cloned();
            let supports_orch = active_runtime
                .as_ref()
                .is_some_and(|r| r.supports_orchestrator);
            let caps = active_runtime
                .as_ref()
                .and_then(|r| r.capabilities.as_ref());
            let effective_model = p.session.display_model.as_deref().or_else(|| {
                active_runtime
                    .as_ref()
                    .and_then(AcpRuntimeEntry::effective_default_model)
            });
            let is_orchestrator_mode =
                supports_orch && effective_model.is_some_and(state::is_any_orchestrator_model_id);

            if is_orchestrator_mode {
                if let Some(rt) = active_runtime {
                    let tid = p.thread_id.clone();
                    return view()
                        .flex_shrink_0()
                        .px_2p5()
                        .py_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .gap_1p5()
                        .child(
                            muted("ORCHESTRATOR")
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(acp_orchestrator_sections(
                            ui,
                            rt,
                            move || {
                                picker.with(|p| {
                                    p.as_ref()
                                        .and_then(|m| m.session.thread_orchestrator.clone())
                                })
                            },
                            move || {
                                picker.with(|p| {
                                    p.as_ref()
                                        .and_then(|m| m.session.inherited_bot_orchestrator.clone())
                                })
                            },
                            Some(sub_menu_open),
                            move |next_orch| {
                                state::update_conversation_orchestrator(ui, tid.clone(), next_orch);
                            },
                        ))
                        .into_element();
                }
            } else if let Some(rt) = active_runtime.as_ref() {
                let supported_efforts = supported_efforts_for_acp_model(rt, effective_model);
                if !supported_efforts.is_empty() {
                    let mut explicit_effort = p
                        .session
                        .thread_effort
                        .as_deref()
                        .map(str::trim)
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_default();
                    if explicit_effort.is_empty()
                        && let Some(c) = caps
                        && let Some(raw_model) = p.session.thread_model.as_deref()
                        && let Some((_, eff)) = extract_collapsed_model_effort(raw_model, &c.models)
                    {
                        explicit_effort = eff.to_owned();
                    }
                    let valid_explicit_effort = (!explicit_effort.is_empty()
                        && is_effort_supported(&supported_efforts, Some(&explicit_effort)))
                    .then_some(explicit_effort);
                    let default_eff_label = state::thread_default_effort_button_label(
                        Some(rt),
                        effective_model,
                        p.session.inherited_bot_effort.as_deref(),
                        &supported_efforts,
                    );
                    let has_explicit_effort = p.session.thread_effort.is_some();
                    let tid = p.thread_id.clone();
                    let mut row = view().flex_row().flex_wrap().items_center().gap_1();
                    {
                        let sel_cur = valid_explicit_effort.clone();
                        let tid_def = tid.clone();
                        row = row.child(compact_segment(
                            default_eff_label,
                            None,
                            move || sel_cur.is_none(),
                            move |_| {
                                if !has_explicit_effort {
                                    return;
                                }
                                state::update_conversation_effort(ui, tid_def.clone(), None);
                            },
                        ));
                    }
                    for level in supported_efforts {
                        let lbl = format_effort_label(&level);
                        let level_cmp = level.trim().to_ascii_lowercase();
                        let level_wire = canonical_acp_effort_value(&level_cmp)
                            .unwrap_or(level_cmp.as_str())
                            .to_owned();
                        let level_click_cmp = level_cmp.clone();
                        let sel_cur = valid_explicit_effort.clone();
                        let sel_click = valid_explicit_effort.clone();
                        let tid_lv = tid.clone();
                        row = row.child(compact_segment(
                            lbl,
                            None,
                            move || effort_matches_level(sel_cur.as_deref(), &level_cmp),
                            move |_| {
                                if effort_matches_level(sel_click.as_deref(), &level_click_cmp) {
                                    return;
                                }
                                state::update_conversation_effort(
                                    ui,
                                    tid_lv.clone(),
                                    Some(level_wire.clone()),
                                );
                            },
                        ));
                    }
                    return view()
                        .flex_shrink_0()
                        .px_2p5()
                        .py_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .gap_1p5()
                        .child(
                            muted("EFFORT")
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(row)
                        .into_element();
                }
            }

            view().into_element()
        }))
        // Footer
        .child(
            view()
                .flex_shrink_0()
                .p_1p5()
                .border_t_1()
                .border_color(BORDER)
                .child(
                    press_target()
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded(px(RADIUS_SM))
                        .hover(|s| s.bg(INSET))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .on_press(move || {
                            popovers.close_if(&state::ComposerPopover::Runtime);
                            ui.open_settings_section("agents");
                        })
                        .child(muted("Agent Runtimes…").text_size(px(12.)))
                        .child(muted("›").text_size(px(13.))),
                ),
        )
}

fn snippets_dropdown_pill(ui: Ui, editor: MarkdownInput, can_send: Memo<bool>) -> impl IntoElement {
    let popovers = ui.chats.popovers.composer_popover;
    let trigger = press_target()
        .h(px(28.))
        .px_2()
        .rounded(px(RADIUS_MD))
        .bg(INSET)
        .hover(|s| s.bg(SELECTED))
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .accessibility_label("Snippets")
        .child(
            icon_tinted(Icon::Bookmark, MUTED)
                .w(px(12.5))
                .h(px(12.5))
                .flex_shrink_0(),
        )
        .child(
            label("Snippets")
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(TEXT),
        )
        .child(
            icon_tinted(Icon::ChevronDown, MUTED)
                .w(px(11.))
                .h(px(11.))
                .flex_shrink_0(),
        );

    nsh_base::popover()
        .open(move || Some(popovers.is_open(&state::ComposerPopover::Snippets)))
        .close_on_press_outside(true)
        .placement(Placement::Top)
        .align(Align::Start)
        .offset(px(6.))
        .margin(px(8.))
        .popup_class(motion::POPUP_CLASS)
        .popup_starting_class(motion::POPUP_STARTING_CLASS)
        .popup_ending_class(motion::POPUP_ENDING_CLASS)
        .on_open_change(move |e: &nsh_base::PopoverEvent| {
            if let nsh_base::PopoverEvent::OpenChange(next, _) = e {
                if *next {
                    if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                        api.hide_completions();
                    }
                    popovers.open(state::ComposerPopover::Snippets);
                } else {
                    popovers.close_if(&state::ComposerPopover::Snippets);
                }
            }
        })
        .trigger(trigger)
        .child(when(
            move || popovers.is_open(&state::ComposerPopover::Snippets),
            move || snippets_popover_body(ui, popovers, can_send),
        ))
}

fn snippets_popover_body(
    ui: Ui,
    popovers: DisclosureState<state::ComposerPopover>,
    can_send: Memo<bool>,
) -> impl IntoElement {
    let search_query = signal(String::new());
    let creating = signal(false);
    let new_title = signal(String::new());
    let new_body = signal(String::new());
    let new_scope = signal(canban_types::PromptSnippetScope::Global);
    let form_error = signal(String::new());
    let saving = signal(false);
    let highlighted_idx = signal(0usize);

    let active_project_id = computed(move || {
        let tid = ui.chats.selected_thread.get();
        ui.snapshot
            .with(|snap| crate::snippets::active_thread_project_id(snap, &tid))
    });

    let grouped = computed(move || {
        let pid = active_project_id.get();
        let q = search_query.get();
        ui.snapshot.with(|snap| {
            crate::snippets::visible_snippets_for_context(&snap.prompt_snippets, pid.as_deref(), &q)
        })
    });

    let flat_items: Memo<Vec<canban_types::PromptSnippet>> = computed(move || {
        let (proj, glob) = grouped.get();
        proj.into_iter().chain(glob).collect()
    });

    effect(move || {
        let len = flat_items.with(Vec::len);
        let cur = highlighted_idx.get_untracked();
        if len == 0 {
            if cur != 0 {
                highlighted_idx.set(0);
            }
        } else if cur >= len {
            highlighted_idx.set(0);
        }
    });

    on_key_with(
        "escape",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            if creating.get_untracked() {
                creating.set(false);
                form_error.set(String::new());
            } else {
                popovers.close_if(&state::ComposerPopover::Snippets);
                ui.chats.composer_focus.update(|n| *n += 1);
            }
        },
    );

    let trigger_send = move |snippet: canban_types::PromptSnippet| {
        if !can_send.get_untracked() {
            return;
        }
        let tid = ui.chats.selected_thread.get_untracked();
        if tid.is_empty() {
            return;
        }
        let snippet_id = snippet.id.clone();
        let outcome = state::send_or_queue_text(ui, tid, snippet.body);
        if let state::DirectSendOutcome::Blocked(reason) = outcome {
            let _ = ui.operation_error.try_set(reason);
        } else {
            crate::snippets::record_snippet_use(ui, snippet_id);
            popovers.close_if(&state::ComposerPopover::Snippets);
        }
    };

    let trigger_insert = move |snippet_id: String, body: String| {
        crate::snippets::record_snippet_use(ui, snippet_id);
        ui.chats.draft.set(body);
        popovers.close_if(&state::ComposerPopover::Snippets);
        ui.chats.composer_focus.update(|n| *n += 1);
    };

    let open_create_form = move |prefill_body: String| {
        let default_scope = if active_project_id.get_untracked().is_some() {
            canban_types::PromptSnippetScope::Project
        } else {
            canban_types::PromptSnippetScope::Global
        };
        new_title.set(String::new());
        new_body.set(prefill_body);
        new_scope.set(default_scope);
        form_error.set(String::new());
        creating.set(true);
    };

    let submit_create = move || {
        if saving.get_untracked() {
            return;
        }
        let title = new_title.get_untracked();
        let body = new_body.get_untracked();
        let scope = new_scope.get_untracked();
        let pid = active_project_id.get_untracked();
        saving.set(true);
        form_error.set(String::new());
        crate::snippets::create_snippet(ui, scope, pid, title, body, false, move |res| {
            let _ = saving.try_set(false);
            match res {
                Ok(_) => {
                    let _ = creating.try_set(false);
                    let _ = new_title.try_set(String::new());
                    let _ = new_body.try_set(String::new());
                    let _ = form_error.try_set(String::new());
                }
                Err(err) => {
                    if !form_error.try_set(err.clone()) {
                        ui.notify_error(format!("Failed to save snippet: {err}"));
                    }
                }
            }
        });
    };

    let search_el = nsh_base::input()
        .w_full()
        .h(px(28.))
        .px_2()
        .rounded(px(RADIUS_SM))
        .bg(INSET)
        .text_size(px(12.))
        .text_color(TEXT)
        .placeholder("Search snippets…")
        .value(move || search_query.get())
        .on_change(move |v: &str| {
            search_query.set(v.to_owned());
            highlighted_idx.set(0);
        });

    effect(move || {
        if creating.get() {
            return;
        }
        on_key_with(
            "up",
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| {
                let len = flat_items.with_untracked(Vec::len);
                if len > 0 {
                    highlighted_idx.update(|i| *i = if *i == 0 { len - 1 } else { *i - 1 });
                }
            },
        );
        on_key_with(
            "down",
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| {
                let len = flat_items.with_untracked(Vec::len);
                if len > 0 {
                    highlighted_idx.update(|i| *i = (*i + 1) % len);
                }
            },
        );
        on_key_with(
            "enter",
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| {
                let idx = highlighted_idx.get_untracked();
                if let Some(snippet) = flat_items.with_untracked(|v| v.get(idx).cloned()) {
                    trigger_send(snippet);
                }
            },
        );
    });

    let draft_has_text = computed(move || !ui.chats.draft.with(|d| d.trim().is_empty()));

    view()
        .w(px(360.))
        .max_h(px(420.))
        .rounded(px(RADIUS))
        .bg(ELEVATED)
        .shadow_lg()
        .overflow_hidden()
        .child(
            // Header: search + Save draft (when draft non-empty) + New
            view()
                .px_2p5()
                .py_2()
                .flex_row()
                .items_center()
                .gap_1p5()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .child(view().flex_1().min_w(px(0.)).child(search_el))
                .child(when(
                    move || draft_has_text.get() && !creating.get(),
                    move || {
                        compact_action("Save draft", Variant::Quiet, move |_| {
                            let body = ui.chats.draft.get_untracked();
                            open_create_form(body);
                        })
                    },
                ))
                .child(compact_action(
                    move || if creating.get() { "Cancel" } else { "+ New" },
                    Variant::Secondary,
                    move |_| {
                        if creating.get_untracked() {
                            creating.set(false);
                            form_error.set(String::new());
                        } else {
                            open_create_form(String::new());
                        }
                    },
                )),
        )
        .child(when(
            move || creating.get(),
            move || {
                let has_project = active_project_id.with(Option::is_some);
                view()
                    .px_2p5()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(BORDER_SUBTLE)
                    .child(
                        nsh_base::input()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .rounded(px(RADIUS_SM))
                            .bg(INSET)
                            .text_size(px(12.))
                            .text_color(TEXT)
                            .placeholder("Title")
                            .value(move || new_title.get())
                            .on_change(move |v: &str| {
                                new_title.set(v.to_owned());
                            }),
                    )
                    .child(when(
                        move || has_project,
                        move || {
                            segmented()
                                .child(compact_segment(
                                    "Project",
                                    None,
                                    move || {
                                        new_scope.get() == canban_types::PromptSnippetScope::Project
                                    },
                                    move |_| {
                                        new_scope.set(canban_types::PromptSnippetScope::Project);
                                    },
                                ))
                                .child(compact_segment(
                                    "Global",
                                    None,
                                    move || {
                                        new_scope.get() == canban_types::PromptSnippetScope::Global
                                    },
                                    move |_| {
                                        new_scope.set(canban_types::PromptSnippetScope::Global);
                                    },
                                ))
                        },
                    ))
                    .child(
                        nsh_base::input()
                            .multiline(true)
                            .w_full()
                            .h(px(76.))
                            .px_2()
                            .py_1p5()
                            .rounded(px(RADIUS_SM))
                            .bg(INSET)
                            .text_size(px(12.))
                            .text_color(TEXT)
                            .placeholder("Prompt text")
                            .value(move || new_body.get())
                            .on_change(move |v: &str| {
                                new_body.set(v.to_owned());
                            }),
                    )
                    .child(when(
                        move || !form_error.with(String::is_empty),
                        move || label(move || form_error.get()).text_xs().text_color(DANGER),
                    ))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap_1p5()
                            .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                creating.set(false);
                                form_error.set(String::new());
                            }))
                            .child(
                                compact_action("Save", Variant::Primary, move |_| submit_create())
                                    .disabled(move || saving.get()),
                            ),
                    )
            },
        ))
        .child(scroll().max_h(px(300.)).child(dynamic(move || {
            let (proj, glob) = grouped.get();
            let query_non_empty = !search_query.with(|q| q.trim().is_empty());
            if proj.is_empty() && glob.is_empty() {
                let empty_msg = if query_non_empty {
                    "No matching snippets"
                } else {
                    "No snippets"
                };
                return view()
                    .px_3()
                    .py_4()
                    .items_center()
                    .child(muted(empty_msg).text_size(px(12.)))
                    .into_element();
            }
            let mut list = view().w_full();
            let mut row_idx = 0usize;
            for (heading, items) in [("PROJECT", proj), ("GLOBAL", glob)] {
                if items.is_empty() {
                    continue;
                }
                list = list.child(
                    view().px_2p5().pt_2().pb_1().child(
                        label(heading)
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED),
                    ),
                );
                for snippet in items {
                    let idx = row_idx;
                    row_idx += 1;
                    let preview = crate::snippets::snippet_preview(&snippet.body, 110);
                    let full_body = snippet.body.clone();
                    let snippet_send = snippet.clone();
                    let body_insert = snippet.body.clone();
                    let snippet_pin = snippet.clone();
                    let is_pinned = snippet.pinned;
                    list = list.child(
                        view()
                            .w_full()
                            .px_2()
                            .py_1()
                            .border_t_1()
                            .border_color(BORDER_SUBTLE)
                            .bg(move || {
                                if highlighted_idx.get() == idx {
                                    INSET.resolve()
                                } else {
                                    ELEVATED.resolve()
                                }
                            })
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .tooltip(hint_tooltip(full_body).placement(Placement::Right))
                                    .child(
                                        press_target()
                                            .w_full()
                                            .px_1()
                                            .py_0p5()
                                            .rounded(px(RADIUS_SM))
                                            .hover(|s| s.bg(INSET))
                                            .disabled(move || !can_send.get())
                                            .on_press(move || {
                                                trigger_send(snippet_send.clone());
                                            })
                                            .child(
                                                view()
                                                    .w_full()
                                                    .min_w(px(0.))
                                                    .gap_0p5()
                                                    .child(
                                                        label(snippet.title.clone())
                                                            .text_size(px(12.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(TEXT)
                                                            .truncate(),
                                                    )
                                                    .child(
                                                        muted(preview)
                                                            .text_size(px(11.5))
                                                            .truncate(),
                                                    ),
                                            ),
                                    ),
                            )
                            .child(
                                press_target()
                                    .w(px(26.))
                                    .h(px(26.))
                                    .rounded(px(RADIUS_SM))
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .hover(|s| s.bg(SELECTED))
                                    .accessibility_label("Insert into draft")
                                    .on_press({
                                        let id_insert = snippet.id.clone();
                                        move || {
                                            trigger_insert(id_insert.clone(), body_insert.clone());
                                        }
                                    })
                                    .child(icon_tinted(Icon::Edit, MUTED).w(px(12.5)).h(px(12.5))),
                            )
                            .child(
                                press_target()
                                    .w(px(26.))
                                    .h(px(26.))
                                    .rounded(px(RADIUS_SM))
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .hover(|s| s.bg(SELECTED))
                                    .accessibility_label(if is_pinned {
                                        "Unpin snippet"
                                    } else {
                                        "Pin snippet"
                                    })
                                    .on_press(move || {
                                        crate::snippets::toggle_pin_snippet(ui, &snippet_pin);
                                    })
                                    .child(
                                        icon_tinted(
                                            Icon::Pin,
                                            if is_pinned { ACCENT } else { MUTED },
                                        )
                                        .w(px(12.5))
                                        .h(px(12.5)),
                                    ),
                            ),
                    );
                }
            }
            list.into_element()
        })))
        .child(
            view()
                .px_2()
                .py_1()
                .border_t_1()
                .border_color(BORDER_SUBTLE)
                .child(
                    press_target()
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded(px(RADIUS_SM))
                        .hover(|s| s.bg(INSET))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .on_press(move || {
                            popovers.close_if(&state::ComposerPopover::Snippets);
                            ui.open_settings_section("snippets");
                        })
                        .child(muted("Manage Snippets…").text_size(px(12.)))
                        .child(muted("›").text_size(px(13.))),
                ),
        )
}

fn workflow_trigger_button(
    ui: Ui,
    editor: MarkdownInput,
    is_streaming: Memo<bool>,
) -> impl IntoElement {
    let popovers = ui.chats.popovers.composer_popover;
    let trigger = view()
        .flex_shrink_0()
        .tooltip(hint_tooltip("Run workflow").placement(Placement::Top))
        .child(
            press_target()
                .app_class(motion::CONTROL_TRANSITION)
                .w(px(28.))
                .h(px(28.))
                .rounded(px(RADIUS_MD))
                .bg(move || {
                    if popovers.is_open(&state::ComposerPopover::Workflow) {
                        SELECTED.resolve()
                    } else {
                        SURFACE.resolve()
                    }
                })
                .items_center()
                .justify_center()
                .hover(|s| s.bg(INSET))
                .accessibility_label("Run workflow")
                .child(icon_tinted(Icon::Trigger, MUTED).w(px(14.)).h(px(14.))),
        );

    nsh_base::popover()
        .open(move || Some(popovers.is_open(&state::ComposerPopover::Workflow)))
        .close_on_press_outside(true)
        .placement(Placement::Top)
        .align(Align::Start)
        .offset(px(6.))
        .margin(px(8.))
        .popup_class(motion::POPUP_CLASS)
        .popup_starting_class(motion::POPUP_STARTING_CLASS)
        .popup_ending_class(motion::POPUP_ENDING_CLASS)
        .on_open_change(move |e: &nsh_base::PopoverEvent| {
            if let nsh_base::PopoverEvent::OpenChange(next, _) = e {
                if *next {
                    if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                        api.hide_completions();
                    }
                    popovers.open(state::ComposerPopover::Workflow);
                } else {
                    popovers.close_if(&state::ComposerPopover::Workflow);
                }
            }
        })
        .trigger(trigger)
        .child(when(
            move || popovers.is_open(&state::ComposerPopover::Workflow),
            move || workflow_popover_body(ui, popovers, is_streaming),
        ))
}

fn workflow_popover_body(
    ui: Ui,
    popovers: DisclosureState<state::ComposerPopover>,
    is_streaming: Memo<bool>,
) -> impl IntoElement {
    let highlighted_idx = signal(0usize);
    let wf_ctx = computed(move || {
        let tid = ui.chats.selected_thread.get();
        ui.snapshot
            .with(|snap| crate::workflow_trigger::workflow_trigger_context_for_thread(snap, &tid))
    });

    effect(move || {
        let len = wf_ctx.with(|c| c.as_ref().map(|x| x.entries.len()).unwrap_or(0));
        let cur = highlighted_idx.get_untracked();
        if len == 0 {
            if cur != 0 {
                highlighted_idx.set(0);
            }
        } else if cur >= len {
            highlighted_idx.set(0);
        }
    });

    let fire_entry = move |opt: canban_types::ManualWorkflowOption| {
        if ui.is_method_pending("workflow.trigger") {
            return;
        }
        let tid = ui.chats.selected_thread.get_untracked();
        if tid.is_empty() {
            return;
        }
        popovers.close_if(&state::ComposerPopover::Workflow);
        crate::workflow_trigger::trigger_workflow(
            ui,
            tid,
            opt.workflow_id,
            opt.entry,
            move |res| match res {
                Ok(Some(promoted_tid)) => {
                    state::open_thread(ui, promoted_tid);
                }
                Ok(None) => {}
                Err(err) => {
                    let _ = ui.operation_error.try_set(err);
                }
            },
        );
    };

    on_key_with(
        "escape",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            popovers.close_if(&state::ComposerPopover::Workflow);
            ui.chats.composer_focus.update(|n| *n += 1);
        },
    );
    on_key_with(
        "up",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            let len = wf_ctx.with_untracked(|c| c.as_ref().map(|x| x.entries.len()).unwrap_or(0));
            if len > 0 {
                highlighted_idx.update(|i| *i = if *i == 0 { len - 1 } else { *i - 1 });
            }
        },
    );
    on_key_with(
        "down",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            let len = wf_ctx.with_untracked(|c| c.as_ref().map(|x| x.entries.len()).unwrap_or(0));
            if len > 0 {
                highlighted_idx.update(|i| *i = (*i + 1) % len);
            }
        },
    );
    on_key_with(
        "enter",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            let idx = highlighted_idx.get_untracked();
            if let Some(opt) =
                wf_ctx.with_untracked(|c| c.as_ref().and_then(|x| x.entries.get(idx).cloned()))
            {
                fire_entry(opt);
            }
        },
    );

    view()
        .w(px(320.))
        .max_h(px(360.))
        .rounded(px(RADIUS))
        .bg(ELEVATED)
        .shadow_lg()
        .overflow_hidden()
        .child(
            view()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    label(move || {
                        let is_conv =
                            wf_ctx.with(|c| c.as_ref().is_some_and(|x| x.is_conversation));
                        let busy = is_streaming.get();
                        if is_conv {
                            if busy { "Queue as Card" } else { "Run as Card" }
                        } else if busy {
                            "Queue Workflow"
                        } else {
                            "Run Workflow"
                        }
                    })
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(TEXT),
                ),
        )
        .child(scroll().max_h(px(260.)).child(dynamic(move || {
            let Some(ctx) = wf_ctx.get() else {
                return view().into_element();
            };
            if ctx.entries.is_empty() {
                return view()
                    .px_3()
                    .py_4()
                    .items_center()
                    .child(muted("No manual workflows").text_size(px(12.)))
                    .into_element();
            }
            let mut list = view().w_full();
            for (idx, opt) in ctx.entries.into_iter().enumerate() {
                let title = if opt.entry.eq_ignore_ascii_case("manual") {
                    opt.workflow_name.clone()
                } else {
                    format!("{} · {}", opt.workflow_name, opt.entry)
                };
                let summary = crate::workflow_trigger::format_step_summary(&opt.step_summary);
                let opt_fire = opt.clone();
                let is_conv = ctx.is_conversation;
                list = list.child(
                    press_target()
                        .w_full()
                        .px_3()
                        .py_2()
                        .when(idx > 0, |s| s.border_t_1().border_color(BORDER_SUBTLE))
                        .bg(move || {
                            if highlighted_idx.get() == idx {
                                INSET.resolve()
                            } else {
                                ELEVATED.resolve()
                            }
                        })
                        .hover(|s| s.bg(INSET))
                        .disabled(move || ui.is_method_pending("workflow.trigger"))
                        .on_press(move || {
                            fire_entry(opt_fire.clone());
                        })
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
                                        .flex_1()
                                        .min_w(px(0.))
                                        .gap_0p5()
                                        .child(
                                            label(title)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(TEXT)
                                                .truncate(),
                                        )
                                        .children((!summary.is_empty()).then(|| {
                                            muted(summary).text_size(px(11.5)).truncate()
                                        })),
                                )
                                .children(is_conv.then(|| {
                                    icon_tinted(Icon::Forward, MUTED)
                                        .w(px(12.))
                                        .h(px(12.))
                                        .flex_shrink_0()
                                })),
                        ),
                );
            }
            list.into_element()
        })))
        .child(
            view()
                .px_2()
                .py_1()
                .border_t_1()
                .border_color(BORDER_SUBTLE)
                .child(
                    press_target()
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded(px(RADIUS_SM))
                        .hover(|s| s.bg(INSET))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .on_press(move || {
                            popovers.close_if(&state::ComposerPopover::Workflow);
                            ui.navigate("workflows");
                        })
                        .child(muted("Open Workflow Studio").text_size(px(12.)))
                        .child(muted("›").text_size(px(13.))),
                ),
        )
}

fn dropdown_option_row(
    title: impl Into<SharedString>,
    selected: bool,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    dropdown_option_row_highlighted(title, selected, false, on_press)
}

fn dropdown_option_row_highlighted(
    title: impl Into<SharedString>,
    selected: bool,
    highlighted: bool,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let title: SharedString = title.into();
    let row_bg = if selected {
        SELECTED
    } else if highlighted {
        INSET
    } else {
        CLEAR
    };
    press_target()
        .w_full()
        .px_2()
        .py_1p5()
        .rounded(px(RADIUS_SM))
        .bg(row_bg)
        .hover(|s| s.bg(if selected { SELECTED } else { INSET }))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .on_press(on_press)
        .child(
            label(title)
                .text_size(px(12.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .truncate()
                .min_w(px(0.)),
        )
        .children(selected.then(|| {
            icon_tinted(Icon::Check, ACCENT)
                .w(px(13.))
                .h(px(13.))
                .flex_shrink_0()
        }))
}

fn parse_file_uris(uris: &[String]) -> Vec<std::path::PathBuf> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        uris.iter()
            .filter_map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
            .collect()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = uris;
        Vec::new()
    }
}

pub(super) fn composer(ui: Ui) -> impl IntoElement {
    let editor = MarkdownInput::new();
    let covered = computed(move || {
        ui.overlays.quick_open.get()
            || !ui.utility_bar.popup.get().is_empty()
            || ui.chats.popovers.rename_conv_open.get()
            || ui.chats.popovers.any_composer_popover_open()
    });
    let current = computed(move || ui.page.get() == "chats" && !ui.files.sidebar_focused.get());
    editor.restore_after(covered, current);

    let last_focus = stored(ui.chats.composer_focus.get_untracked());
    effect(move || {
        let ticket = ui.chats.composer_focus.get();
        if last_focus.replace(ticket) != ticket && ui.page.get_untracked() == "chats" {
            spawn(async move {
                next_frame().await;
                editor.focus();
            });
        }
    });

    let shortcut_allowed = move || {
        ui.page.get() == "chats"
            && !ui.files.sidebar_focused.get()
            && !ui.overlays.quick_open.get()
            && ui.utility_bar.popup.get().is_empty()
            && !ui.chats.popovers.rename_conv_open.get()
            && !ui.chats.popovers.any_composer_popover_open()
    };

    editor.on_submit(shortcut_allowed, move || {
        state::handle_submit_shortcut(ui);
    });

    // Shift+Cmd+Enter -> immediate Steer via `chat.steer`.
    effect(move || {
        if !editor.active.get() || editor.held.get() || !shortcut_allowed() {
            return;
        }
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
                state::handle_steer_shortcut(ui);
            },
        );
    });

    // Up/Down arrows navigate composer input history only when the composer is empty
    // or already browsing history. While the user has unsent text (including `/`, `#`,
    // `@` completion triggers), we do not bind Up/Down here at all so NSH Editor's
    // completion popup (`follow_completion`) and native caret movement own the arrows
    // without LIFO keymap conflicts.
    let history_arrows_active = computed(move || {
        ui.chats.draft.with(String::is_empty) || ui.chats.input_history_browsing.get()
    });
    effect(move || {
        let _ = editor.focus_epoch.get();
        if !editor.active.get()
            || editor.held.get()
            || !shortcut_allowed()
            || !history_arrows_active.get()
        {
            return;
        }
        let bind_arrows = move || {
            if !editor.active.get_untracked()
                || editor.held.get_untracked()
                || !history_arrows_active.get_untracked()
            {
                return;
            }
            on_key_with(
                "up",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    ..Default::default()
                },
                move |_| {
                    let at_first_line = editor
                        .editor
                        .api::<nsh_base::EditorApi>()
                        .map(|api| {
                            let val = api.value();
                            let line = api.selections().last().map(|s| s.head.line).unwrap_or(0);
                            state::caret_on_first_line(&val, line)
                        })
                        .unwrap_or(true);
                    if at_first_line && state::composer_history_up(ui).is_some() {
                        if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                            api.hide_completions();
                        }
                        spawn(async move {
                            next_frame().await;
                            if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                                let val = api.value();
                                let first_line_utf16 = val
                                    .split('\n')
                                    .next()
                                    .map(|s| s.encode_utf16().count() as u32)
                                    .unwrap_or(0);
                                let pos = api.offset_to_position(first_line_utf16);
                                api.set_selections(vec![nsh_base::EditorSelection::caret(pos)]);
                            }
                        });
                        return;
                    }
                    if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                        api.run(nsh_base::EditorCommand::MoveUp);
                    }
                },
            );
            on_key_with(
                "down",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    ..Default::default()
                },
                move |_| {
                    let browsing = state::is_browsing_input_history(ui);
                    let at_last_line = editor
                        .editor
                        .api::<nsh_base::EditorApi>()
                        .map(|api| {
                            let val = api.value();
                            let line = api.selections().last().map(|s| s.head.line).unwrap_or(0);
                            state::caret_on_last_line(&val, line)
                        })
                        .unwrap_or(true);
                    if browsing && at_last_line && state::composer_history_down(ui).is_some() {
                        if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                            api.hide_completions();
                        }
                        spawn(async move {
                            next_frame().await;
                            if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                                let end = api.offset_to_position(u32::MAX);
                                api.set_selections(vec![nsh_base::EditorSelection::caret(end)]);
                            }
                        });
                        return;
                    }
                    if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                        api.run(nsh_base::EditorCommand::MoveDown);
                    }
                },
            );
        };
        bind_arrows();
        set_timeout(std::time::Duration::ZERO, bind_arrows);
    });

    editor.on_paste_files(move |files, uris| {
        state::attach_pasted_and_paths(ui, files, parse_file_uris(&uris));
    });

    let session_usage = computed(move || {
        let tid = ui.chats.selected_thread.get();
        ui.chats
            .turn_sync
            .session_usage
            .with(|m| m.get(&tid).cloned())
    });

    let scope_project = computed(move || {
        let tid = ui.chats.selected_thread.get();
        ui.snapshot
            .with(|s| state::thread_scope_project_id(s, &tid))
            .unwrap_or_default()
    });

    let composer_placeholder = computed(move || {
        let tid = ui.chats.selected_thread.get();
        let hosts = ui.hosts.get();
        let profiles = ui.runtimes.get();
        let streaming = state::thread_is_streaming_reactive(ui, &tid);
        let thread_host = ui.snapshot.with(|snap| {
            state::bot_for_thread(snap, &tid)
                .map(|b| snap.host_of(&b.id).to_owned())
                .unwrap_or_else(|| snap.host_of(&tid).to_owned())
        });
        let runtimes = state::acp_runtimes_for_host(ui, &thread_host);
        let has_acp_runtime = state::has_available_acp_runtime(&runtimes, &profiles);
        ui.snapshot.with(|snap| {
            let thread = snap.chat_threads.iter().find(|t| t.id == tid);
            if let Some(ext) = thread.and_then(|t| t.external_channel.as_ref()) {
                let chat_title = ext
                    .chat_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| thread.map(|t| t.title.trim()).filter(|s| !s.is_empty()))
                    .unwrap_or("chat");
                if let Some(handle) = ext
                    .account_handle
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let h = handle.trim_start_matches('@');
                    return format!("Reply as @{h} to {chat_title}…");
                }
                return format!("Reply to {chat_title}…");
            }
            let bot = state::bot_for_thread(snap, &tid);
            if bot.as_ref().is_some_and(|b| !b.enabled) {
                return "Bot disabled".to_owned();
            }
            if !has_acp_runtime {
                return "No agent runtime configured".to_owned();
            }
            if state::is_host_offline(snap, &hosts, &thread_host) {
                if let Some(card) = state::card_for_thread(snap, &tid).filter(|c| c.number > 0) {
                    return format!("Message #{} (queues offline)…", card.number);
                }
                return "Message (queues offline)…".to_owned();
            }
            if streaming {
                return format!(
                    "Queue follow-up, or {} to steer…",
                    crate::commands::shortcuts::STEER_DISPLAY
                );
            }
            "Message, #Task, #file, or /command…".to_owned()
        })
    });

    let (source, reference_error) = crate::references::attach_with_commands(
        ui,
        editor,
        editor
            .embedded_source(
                ui.chats.draft,
                "Message",
                "Message, #Task, #file, or /command…",
                9,
            )
            .font_family("system-ui, -apple-system, BlinkMacSystemFont, Segoe UI, sans-serif")
            .placeholder(move || Some(SharedString::from(composer_placeholder.get()))),
        ui.chats.draft,
        scope_project,
        crate::references::ReferenceFormat::Markdown,
        Some(ui.chats.catalog.commands),
    );

    // Fetch `acp.commands.list` whenever the active host, effective ACP runtime,
    // or workspace scope (project / card worktree) changes, or when a `bot_commands`
    // push event arrives.
    let active_commands_key = computed(move || {
        let tid = ui.chats.selected_thread.get();
        if tid.is_empty() {
            return None;
        }
        let host = ui.snapshot.with(|snap| {
            state::bot_for_thread(snap, &tid)
                .map(|b| snap.host_of(&b.id).to_owned())
                .unwrap_or_else(|| snap.host_of(&tid).to_owned())
        });
        let runtimes = state::acp_runtimes_for_host(ui, &host);
        ui.snapshot.with(|snap| {
            let agent = state::effective_acp_agent_for_thread(snap, &tid, &runtimes);
            let scope_key = state::commands_scope_key_for_thread(snap, &tid);
            let project_id = state::thread_scope_project_id(snap, &tid);
            Some((host, agent, scope_key, tid.clone(), project_id))
        })
    });
    let last_commands_key = stored(Option::<(String, String, String)>::None);
    let last_cmd_event_seq = stored(0u64);
    effect(move || {
        let full_key = active_commands_key.get();
        let cache_key = full_key
            .as_ref()
            .map(|(host, agent, scope, _, _)| (host.clone(), agent.clone(), scope.clone()));
        let (ev_seq, _ev_bot_id) = ui.chats.catalog.commands_event.get();
        let ready = ui.snapshot_ready.get();
        let prev_key = last_commands_key.with(|k| k.clone());
        let prev_seq = last_cmd_event_seq.get();

        let key_changed = prev_key != cache_key;
        let event_bumped = ev_seq != prev_seq && full_key.is_some();

        if key_changed {
            last_commands_key.replace(cache_key);
        }
        if ev_seq != prev_seq {
            last_cmd_event_seq.replace(ev_seq);
        }

        if !ready && full_key.is_none() {
            return;
        }
        if key_changed || event_bumped {
            match full_key {
                Some((host_id, acp_agent, scope_key, thread_id, project_id)) => {
                    state::load_acp_commands(
                        ui, host_id, acp_agent, scope_key, thread_id, project_id,
                    )
                }
                None => state::load_acp_commands(
                    ui,
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    None,
                ),
            }
        }
    });

    let picker_requested = signal(false);
    effect(move || {
        if !picker_requested.get() || editor.focused.get() {
            return;
        }
        picker_requested.set(false);
        ui.spawn(async move {
            ui.overlays.native_modal.set(true);
            next_frame().await;
            let result = file_dialog()
                .title("Attach images")
                .button_label("Attach")
                .open_files()
                .await;
            ui.overlays.native_modal.set(false);
            if !editor.held.try_set(false) {
                return;
            }
            match result {
                Ok(paths) if !paths.is_empty() => {
                    state::attach_pasted_and_paths(ui, Vec::new(), paths);
                }
                Ok(_) => {}
                Err(err) => {
                    let _ = ui.operation_error.try_set(err);
                }
            }
            editor.focus();
        });
    });

    let footer_model = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let profiles = ui.runtimes.get();
        let hosts = ui.hosts.get();
        let thread_host = ui.snapshot.with(|snap| {
            state::bot_for_thread(snap, &thread_id)
                .map(|b| snap.host_of(&b.id).to_owned())
                .unwrap_or_else(|| snap.host_of(&thread_id).to_owned())
        });
        let runtimes = state::acp_runtimes_for_host(ui, &thread_host);
        let has_acp_runtime = state::has_available_acp_runtime(&runtimes, &profiles);
        let stopping = ui
            .chats
            .turn_sync
            .stopping_threads
            .with(|s| s.contains(&thread_id));
        let queued_stop = ui
            .chats
            .queued_stop_threads
            .with(|s| s.contains(&thread_id));
        let streaming = state::thread_is_streaming_reactive(ui, &thread_id);
        ui.snapshot.with(|snap| {
            let host_offline = state::is_host_offline(snap, &hosts, &thread_host);
            let host_name = state::resolve_host_display_name(snap, &hosts, &thread_host);
            let thread = snap.chat_threads.iter().find(|t| t.id == thread_id);
            let bot = state::bot_for_thread(snap, &thread_id);
            let bot_id = bot.as_ref().map(|b| b.id.clone());
            let bot_enabled = bot.as_ref().is_none_or(|b| b.enabled);
            let supports_image = state::thread_supports_image(&runtimes, thread, bot.as_ref());
            ComposerFooterModel {
                thread_id,
                host_id: thread_host,
                host_name,
                host_offline,
                bot_id,
                bot_enabled,
                supports_image,
                has_acp_runtime,
                streaming,
                stopping,
                queued_stop,
            }
        })
    });

    let model_picker = computed(move || build_composer_model_picker(ui));

    let queued_for_thread = computed(move || {
        let tid = ui.chats.selected_thread.get();
        let items: Vec<QueuedChatMessage> = ui
            .chats
            .queued_messages
            .with(|q| q.get(&tid).cloned().unwrap_or_default());
        (tid, items)
    });

    let images_for_thread = computed(move || {
        let tid = ui.chats.selected_thread.get();
        let items: Vec<ChatImageAttachment> = ui
            .chats
            .composer
            .images_by_thread
            .with(|m| m.get(&tid).cloned().unwrap_or_default());
        (tid, items)
    });

    let composer_non_empty = computed(move || {
        let has_text = ui.chats.draft.with(|d| !d.trim().is_empty());
        let has_images = images_for_thread.with(|(_, imgs)| !imgs.is_empty());
        has_text || has_images
    });

    let max_height = signal(180.);

    view()
        .w_full()
        .flex_shrink_0()
        .px_6()
        .pt_1()
        .pb_3()
        .bg(BACKGROUND)
        .items_center()
        .on_file_drop(move |e: &nsh_core::element::FileDropEvent| {
            state::attach_pasted_and_paths(ui, Vec::new(), parse_file_uris(&e.uris));
        })
        .on_touch(move |e: &nsh_core::TouchEvent| {
            if e.phase == nsh_core::TouchPhase::Start && ui.files.sidebar_focused.get_untracked() {
                ui.files.sidebar_focused.set(false);
            }
        })
        .child(when(
            move || footer_model.with(|fm| fm.host_offline),
            move || {
                dynamic(move || {
                    let fm = footer_model.get();
                    if !fm.host_offline {
                        return view().into_element();
                    }
                    let host_label = if fm.host_name.trim().is_empty() {
                        "Host".to_owned()
                    } else {
                        format!("Host {}", fm.host_name.trim())
                    };
                    let hid = fm.host_id.clone();
                    view()
                        .w_full()
                        .max_w(px(FEED_MAX_WIDTH))
                        .pb_1p5()
                        .child(
                            view()
                                .w_full()
                                .py_1p5()
                                .px_2()
                                .border_b_1()
                                .border_color(BORDER)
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
                                        .child(status_dot(ATTENTION))
                                        .child(
                                            muted(format!(
                                                "{host_label} offline · messages queue locally"
                                            ))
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
                                        .child(compact_action(
                                            "Reconnect",
                                            Variant::Secondary,
                                            move |_| {
                                                crate::hosts::reconnect_host(ui, Some(hid.clone()));
                                            },
                                        ))
                                        .child(compact_action(
                                            "Hosts",
                                            Variant::Quiet,
                                            move |_| {
                                                crate::hosts::toggle_popover(ui);
                                            },
                                        )),
                                ),
                        )
                        .into_element()
                })
            },
        ))
        .child({
            let pinned_chips = computed(move || {
                let tid = ui.chats.selected_thread.get();
                let chips = ui.snapshot.with(|snap| {
                    let pid = crate::snippets::active_thread_project_id(snap, &tid);
                    crate::snippets::pinned_chips_for_context(
                        &snap.prompt_snippets,
                        pid.as_deref(),
                        crate::snippets::MAX_PINNED_CHIPS,
                    )
                });
                (tid, chips)
            });
            when(
                move || pinned_chips.with(|(_, chips)| !chips.is_empty()),
                move || {
                    dynamic(move || {
                        let (tid, chips) = pinned_chips.get();
                        let fm = footer_model.get();
                        let can_send = fm.bot_enabled && fm.has_acp_runtime;
                        let mut row = view()
                            .w_full()
                            .max_w(px(FEED_MAX_WIDTH))
                            .pb_1p5()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5();
                        for chip in chips {
                            let tid_send = tid.clone();
                            let chip_id = chip.id.clone();
                            let body_send = chip.body.clone();
                            let tooltip_body = chip.body.clone();
                            let is_pinned = chip.pinned;
                            row = row.child(
                                view()
                                    .tooltip(hint_tooltip(tooltip_body).placement(Placement::Top))
                                    .child(
                                        press_target()
                                            .h(px(24.))
                                            .px_2()
                                            .rounded(px(RADIUS_MD))
                                            .bg(INSET)
                                            .hover(|s| s.bg(SELECTED))
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .max_w(px(180.))
                                            .disabled(move || !can_send)
                                            .on_press(move || {
                                                if tid_send.is_empty() {
                                                    return;
                                                }
                                                if let state::DirectSendOutcome::Blocked(reason) =
                                                    state::send_or_queue_text(
                                                        ui,
                                                        tid_send.clone(),
                                                        body_send.clone(),
                                                    )
                                                {
                                                    let _ = ui.operation_error.try_set(reason);
                                                } else {
                                                    crate::snippets::record_snippet_use(
                                                        ui,
                                                        chip_id.clone(),
                                                    );
                                                }
                                            })
                                            .child(
                                                icon_tinted(
                                                    if is_pinned {
                                                        Icon::Pin
                                                    } else {
                                                        Icon::Bookmark
                                                    },
                                                    if is_pinned { ACCENT } else { MUTED },
                                                )
                                                .w(px(11.))
                                                .h(px(11.))
                                                .flex_shrink_0(),
                                            )
                                            .child(
                                                label(chip.title)
                                                    .text_size(px(11.5))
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
                },
            )
        })
        .child(
            crate::components::composer::desktop_composer_card(editor)
                .max_w(px(FEED_MAX_WIDTH))
                .child(when(
                    move || queued_for_thread.with(|(_, items)| !items.is_empty()),
                    move || {
                        dynamic(move || {
                            let (tid, items) = queued_for_thread.get();
                            let count = items.len();
                            let full_preview = items
                                .first()
                                .map(|i| i.preview(usize::MAX))
                                .unwrap_or_default();
                            let tid_steer = tid.clone();
                            let tid_edit = tid.clone();
                            let tid_rm = tid;
                            crate::components::composer::desktop_queue_bar(
                                count,
                                full_preview,
                                move || ui.is_method_pending("chat.steer"),
                                move |_| {
                                    state::steer_queue(ui, tid_steer.clone());
                                },
                                move |_| {
                                    state::edit_queued_head(ui, tid_edit.clone());
                                },
                                move |_| {
                                    state::remove_queued_head(ui, tid_rm.clone());
                                },
                            )
                            .into_element()
                        })
                    },
                ))
                .child({
                    let queued_workflow = computed(move || {
                        let tid = ui.chats.selected_thread.get();
                        ui.snapshot.with(|snap| {
                            crate::workflow_trigger::queued_workflow_for_thread(snap, &tid)
                        })
                    });
                    when(
                        move || queued_workflow.with(Option::is_some),
                        move || {
                            dynamic(move || {
                                let Some(qw) = queued_workflow.get() else {
                                    return view().into_element();
                                };
                            let wf_label = crate::workflow_trigger::queued_workflow_label(&qw);
                            let tid_cancel = qw.thread_id.clone();
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .px_3()
                                .py_1p5()
                                .border_b_1()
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
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            icon_tinted(Icon::Trigger, ACCENT)
                                                .w(px(12.5))
                                                .h(px(12.5))
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            label(format!("Next · Workflow: {wf_label}"))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(TEXT)
                                                .truncate()
                                                .min_w(px(0.)),
                                        ),
                                )
                                .child(
                                    press_target()
                                        .w(px(22.))
                                        .h(px(22.))
                                        .rounded(px(RADIUS_SM))
                                        .items_center()
                                        .justify_center()
                                        .flex_shrink_0()
                                        .hover(|s| s.bg(SELECTED))
                                        .accessibility_label("Cancel queued workflow")
                                        .disabled(move || {
                                            ui.is_method_pending("workflow.queue.cancel")
                                        })
                                        .on_press(move || {
                                            crate::workflow_trigger::cancel_queued_workflow(
                                                ui,
                                                tid_cancel.clone(),
                                            );
                                        })
                                        .child(
                                            icon_tinted(Icon::Close, MUTED)
                                                .w(px(12.))
                                                .h(px(12.)),
                                        ),
                                )
                                .into_element()
                            })
                        },
                    )
                })
                .child(when(
                    move || images_for_thread.with(|(_, imgs)| !imgs.is_empty()),
                    move || {
                        dynamic(move || {
                            let (tid, imgs) = images_for_thread.get();
                            let mut row = view()
                                .px_3()
                                .pt_2()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_1p5();
                            for img in imgs {
                                let tid_rm = tid.clone();
                                let img_id = img.id.clone();
                                let thumb_uri =
                                    format!("data:{};base64,{}", img.mime_type, img.data_base64);
                                row = row.child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .pl_1()
                                        .pr_1()
                                        .py_0p5()
                                        .rounded(px(RADIUS_MD))
                                        .bg(INSET)
                                        .max_w(px(220.))
                                        .child(
                                            image(thumb_uri)
                                                .w(px(20.))
                                                .h(px(20.))
                                                .rounded(px(RADIUS_SM))
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            label(img.name)
                                                .text_size(px(11.5))
                                                .truncate()
                                                .min_w(px(0.)),
                                        )
                                        .child(
                                            press_target()
                                                .w(px(18.))
                                                .h(px(18.))
                                                .rounded(px(RADIUS_SM))
                                                .items_center()
                                                .justify_center()
                                                .hover(|s| s.bg(SELECTED))
                                                .accessibility_label(|| {
                                                    Some("Remove image attachment".into())
                                                })
                                                .on_press(move || {
                                                    state::remove_image_attachment(
                                                        ui,
                                                        tid_rm.clone(),
                                                        img_id.clone(),
                                                    );
                                                })
                                                .child(
                                                    icon_tinted(Icon::Close, MUTED)
                                                        .w(px(11.))
                                                        .h(px(11.)),
                                                ),
                                        ),
                                );
                            }
                            row.into_element()
                        })
                    },
                ))
                .child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .px_3()
                        .pt_2p5()
                        .pb_1()
                        .child(editor.render_embedded(ui.chats.draft, source, true, max_height)),
                )
                .child(
                    view()
                        .w_full()
                        .min_h(px(32.))
                        .px_2p5()
                        .pb_1p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .min_w(px(0.))
                                .flex_shrink(1.0)
                                .child(when(
                                    move || footer_model.with(|fm| fm.supports_image),
                                    move || {
                                        view()
                                            .flex_shrink_0()
                                            .tooltip(
                                                hint_tooltip("Attach images")
                                                    .placement(Placement::Top),
                                            )
                                            .child(
                                                press_target()
                                                    .app_class(motion::CONTROL_TRANSITION)
                                                    .w(px(28.))
                                                    .h(px(28.))
                                                    .rounded(px(RADIUS_MD))
                                                    .items_center()
                                                    .justify_center()
                                                    .hover(|s| s.bg(INSET))
                                                    .focus(|s| s.border_1().border_color(ACCENT))
                                                    .accessibility_label("Attach images")
                                                    .disabled(move || editor.held.get())
                                                    .on_press(move || {
                                                        editor.held.set(true);
                                                        picker_requested.set(true);
                                                        if let Some(api) = editor
                                                            .editor
                                                            .api::<nsh_base::EditorApi>(
                                                        ) {
                                                            api.blur();
                                                        }
                                                    })
                                                    .child(
                                                        icon_tinted(Icon::Paperclip, MUTED)
                                                            .w(px(14.))
                                                            .h(px(14.)),
                                                    ),
                                            )
                                    },
                                ))
                                .child(when(
                                    move || {
                                        let tid = ui.chats.selected_thread.get();
                                        ui.snapshot.with(|snap| {
                                            crate::workflow_trigger::workflow_trigger_context_for_thread(
                                                snap, &tid,
                                            )
                                            .is_some()
                                        })
                                    },
                                    move || {
                                        workflow_trigger_button(
                                            ui,
                                            editor,
                                            computed(move || footer_model.with(|fm| fm.streaming)),
                                        )
                                    },
                                ))
                                .child(snippets_dropdown_pill(
                                    ui,
                                    editor,
                                    computed(move || {
                                        footer_model
                                            .with(|fm| fm.bot_enabled && fm.has_acp_runtime)
                                    }),
                                ))
                                .child(when(
                                    move || model_picker.with(Option::is_some),
                                    move || {
                                        view()
                                            .min_w(px(0.))
                                            .flex_shrink(1.0)
                                            .child(acp_runtime_dropdown_pill(ui, model_picker))
                                    },
                                )),
                        )
                        .child(dynamic(move || {
                            let fm = footer_model.get();
                            let su = session_usage.get();
                            let mut right = view()
                                .min_h(px(28.))
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .flex_shrink_0();
                            if let Some(usage) = su.filter(|u| !u.is_empty()) {
                                right = right.child(render_session_token_usage(usage));
                            }
                            if !fm.bot_enabled {
                                right = right.child(status("Disabled", Tone::Neutral));
                                if let Some(bid) = fm.bot_id.clone() {
                                    right = right.child(
                                        compact_action("Enable", Variant::Primary, move |_| {
                                            state::enable_bot(ui, bid.clone());
                                        })
                                        .disabled(move || ui.is_method_pending("bot.update")),
                                    );
                                }
                            } else if fm.queued_stop {
                                right = right.child(status("Stop queued", Tone::Attention)).child(
                                    crate::components::composer::desktop_send_button(
                                        false,
                                        move || !composer_non_empty.get(),
                                        move |_| {
                                            state::send_message(ui);
                                        },
                                    ),
                                );
                            } else if fm.streaming {
                                let tid_cancel = fm.thread_id.clone();
                                let is_stopping = fm.stopping;
                                right = right
                                    .child(when(
                                        move || composer_non_empty.get(),
                                        move || {
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .flex_shrink_0()
                                                .child(
                                                    crate::components::composer::desktop_steer_button(
                                                        move || is_stopping,
                                                        move |_| {
                                                            state::steer_now(ui);
                                                        },
                                                    ),
                                                )
                                                .child(
                                                    crate::components::composer::desktop_queue_button(
                                                        || false,
                                                        move |_| {
                                                            state::enqueue_current(ui);
                                                        },
                                                    ),
                                                )
                                        },
                                    ))
                                    .child(crate::components::composer::desktop_stop_button(
                                        move || is_stopping,
                                        move |_| {
                                            state::cancel_streaming(ui, tid_cancel.clone());
                                        },
                                    ));
                            } else if !fm.has_acp_runtime {
                                right = right.child(compact_action(
                                    "Setup Agent Runtime",
                                    Variant::Primary,
                                    move |_| ui.open_settings_section("agents"),
                                ));
                            } else {
                                right =
                                    right.child(crate::components::composer::desktop_send_button(
                                        false,
                                        move || !composer_non_empty.get(),
                                        move |_| {
                                            state::send_message(ui);
                                        },
                                    ));
                            }

                            right.into_element()
                        })),
                )
                .child(when(
                    move || !reference_error.get().is_empty(),
                    move || {
                        view()
                            .px_3()
                            .pb_2()
                            .child(notice(move || reference_error.get(), Tone::Attention))
                    },
                )),
        )
}

fn format_tokens_compact(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 100_000 {
        format!("{}k", (n + 500) / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn render_session_token_usage(summary: canban_types::SessionTokenUsage) -> View {
    let mut inline_parts: Vec<String> = Vec::with_capacity(2);
    if let Some(ctx) = summary.context.filter(|c| !c.is_empty()) {
        if let Some(win) = ctx.window_tokens.filter(|&w| w > 0) {
            inline_parts.push(format!(
                "{}/{}",
                format_tokens_compact(ctx.used_tokens),
                format_tokens_compact(win)
            ));
        } else {
            inline_parts.push(format_tokens_compact(ctx.used_tokens));
        }
    }
    if let Some(ratio) = summary.usage.cache_hit_ratio() {
        inline_parts.push(format!("Cache {:.0}%", ratio * 100.0));
    }
    let inline_text = if inline_parts.is_empty() {
        format!(
            "{} tok",
            format_tokens_compact(summary.usage.total_tokens())
        )
    } else {
        inline_parts.join(" · ")
    };

    let mut tip_lines: Vec<String> = Vec::new();
    if let Some(ctx) = summary.context.filter(|c| !c.is_empty()) {
        if let Some(win) = ctx.window_tokens.filter(|&w| w > 0) {
            let pct = ctx.utilization_ratio().unwrap_or(0.0) * 100.0;
            tip_lines.push(format!(
                "Context {} / {} ({:.0}%)",
                format_tokens_compact(ctx.used_tokens),
                format_tokens_compact(win),
                pct
            ));
        } else {
            tip_lines.push(format!(
                "Context {}",
                format_tokens_compact(ctx.used_tokens)
            ));
        }
    }
    let total_in = summary.usage.total_input_tokens();
    if let Some(ratio) = summary.usage.cache_hit_ratio() {
        tip_lines.push(format!("Cache hit {:.1}%", ratio * 100.0));
    }
    if total_in > 0 {
        let mut detail = format!(
            "Input {} (Cached {} · Uncached {}",
            format_tokens_compact(total_in),
            format_tokens_compact(summary.usage.cached_read_tokens),
            format_tokens_compact(summary.usage.uncached_input_tokens),
        );
        if summary.usage.cached_write_tokens > 0 {
            detail.push_str(&format!(
                " · Write {}",
                format_tokens_compact(summary.usage.cached_write_tokens)
            ));
        }
        detail.push(')');
        tip_lines.push(detail);
    }
    if summary.usage.output_tokens > 0 {
        if summary.usage.thought_tokens > 0 {
            tip_lines.push(format!(
                "Output {} (Thought {})",
                format_tokens_compact(summary.usage.output_tokens),
                format_tokens_compact(summary.usage.thought_tokens),
            ));
        } else {
            tip_lines.push(format!(
                "Output {}",
                format_tokens_compact(summary.usage.output_tokens)
            ));
        }
    }
    if summary.turns > 0 {
        tip_lines.push(format!(
            "{} {}",
            summary.turns,
            if summary.turns == 1 { "turn" } else { "turns" }
        ));
    }
    let tip = tip_lines.join("\n");

    view()
        .flex_row()
        .items_center()
        .px_1p5()
        .py_0p5()
        .rounded(px(RADIUS_SM))
        .hover(|s| s.bg(INSET))
        .tooltip(hint_tooltip(tip).placement(Placement::Top))
        .child(
            text(inline_text)
                .font_family(MONO_FONT)
                .tabular_nums()
                .text_size(px(11.))
                .text_color(MUTED),
        )
}

pub(super) fn acp_agent_selector_list(
    ui: Ui,
    host_id: impl Fn() -> String + Copy + 'static,
    selected_id: impl Fn() -> String + Copy + 'static,
    on_select: impl Fn(String) + Copy + 'static,
) -> impl IntoElement {
    let runtimes = computed(move || {
        let hid = host_id();
        let st = state::acp_runtimes_for_host(ui, &hid);
        if st.runtimes.is_empty() {
            AcpRuntimesState::fallback_preview().runtimes
        } else {
            st.runtimes
        }
    });

    view()
        .gap_1p5()
        .min_w(px(0.))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(muted("Agent Runtime").text_size(px(11.5)))
                .child(compact_action(
                    "Agent Runtimes…",
                    Variant::Quiet,
                    move |_| {
                        ui.open_settings_section("agents");
                    },
                )),
        )
        .child(dynamic(move || {
            let entries = runtimes.get();
            let current = selected_id();
            let mut list = view().gap_0().min_w(px(0.));
            for rt in entries {
                let is_sel = rt.id.eq_ignore_ascii_case(&current);
                let rid = rt.id.clone();
                let display = if rt.name.trim().is_empty() {
                    rt.id.clone()
                } else {
                    rt.name.clone()
                };
                list = list.child(
                    press_target()
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .bg(if is_sel { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(if is_sel { SELECTED } else { INSET }))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_press(move || on_select(rid.clone()))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .min_w(px(0.))
                                .flex_1()
                                .overflow_hidden()
                                .child(
                                    icon_tinted(
                                        acp_runtime_icon(&rt.id),
                                        if is_sel { ACCENT } else { MUTED },
                                    )
                                    .w(px(14.))
                                    .h(px(14.))
                                    .flex_shrink_0(),
                                )
                                .child(
                                    label(display)
                                        .text_size(px(12.5))
                                        .font_weight(if is_sel {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .children(
                                    (!rt.installed).then(|| muted("Missing").text_size(px(11.))),
                                )
                                .children(is_sel.then(|| {
                                    icon_tinted(Icon::Check, ACCENT).w(px(13.)).h(px(13.))
                                })),
                        ),
                );
            }
            list.into_element()
        }))
}

use state::{
    acp_model_display_name, acp_model_options_for_runtime, acp_orchestrator_role_models,
    canonical_acp_effort_value, default_effort_for_acp_model, default_orchestrator_role_model,
    effort_matches_level, extract_collapsed_model_effort, format_effort_label, is_effort_supported,
    normalize_selected_model_id, supported_efforts_for_acp_model,
    supported_efforts_for_orchestrator_role,
};

pub(super) fn acp_model_combobox(
    ui: Ui,
    host_id: impl Fn() -> String + Copy + 'static,
    selected_agent: impl Fn() -> String + Copy + 'static,
    selected_model: impl Fn() -> Option<String> + Copy + 'static,
    on_select_model: impl Fn(Option<String>) + Copy + 'static,
) -> impl IntoElement {
    let dropdown_open = signal(false);
    let search_query = signal(String::new());

    dynamic(move || {
        let hid = host_id();
        let agent = selected_agent();
        let raw_rt = state::acp_runtimes_for_host(ui, &hid);
        let rt_state = if raw_rt.loaded || !raw_rt.runtimes.is_empty() {
            raw_rt
        } else {
            AcpRuntimesState::fallback_preview()
        };
        let Some(rt_entry) = rt_state.runtime(&agent) else {
            return view().into_element();
        };
        let collapsed = acp_model_options_for_runtime(rt_entry);
        if collapsed.is_empty() {
            return view().into_element();
        }
        let default_row_label = rt_entry
            .effective_default_model()
            .map(|dm| acp_model_display_name(Some(rt_entry), dm))
            .filter(|s| !s.is_empty())
            .map(|disp| format!("Default ({disp})"))
            .unwrap_or_else(|| "Default".to_owned());
        let default_trigger_label = default_row_label.clone();
        let models_for_trigger = collapsed.clone();
        let models_for_list = collapsed;

        view()
            .gap_1()
            .min_w(px(0.))
            .child(muted("Model").text_size(px(11.5)))
            .child(
                press_target()
                    .w_full()
                    .h(px(30.))
                    .px_2p5()
                    .rounded(px(RADIUS_MD))
                    .bg(INSET)
                    .border_1()
                    .border_color(move || if dropdown_open.get() { ACCENT } else { BORDER })
                    .hover(|s| s.bg(SELECTED))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_press(move || {
                        let next = !dropdown_open.get_untracked();
                        dropdown_open.set(next);
                        if !next {
                            search_query.set(String::new());
                        }
                    })
                    .child(
                        label(move || {
                            let cur = selected_model();
                            let trimmed = cur.as_deref().map(str::trim).unwrap_or("");
                            if trimmed.is_empty() {
                                default_trigger_label.clone()
                            } else {
                                let normalized =
                                    normalize_selected_model_id(trimmed, &models_for_trigger);
                                models_for_trigger
                                    .iter()
                                    .find(|m| m.id.eq_ignore_ascii_case(normalized))
                                    .map(|m| {
                                        if m.name.trim().is_empty() {
                                            m.id.clone()
                                        } else {
                                            m.name.clone()
                                        }
                                    })
                                    .unwrap_or_else(|| normalized.to_owned())
                            }
                        })
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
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
            .child(when(
                move || dropdown_open.get(),
                move || {
                    let models = models_for_list.clone();
                    let def_row_lbl = default_row_label.clone();
                    view()
                        .pt_1()
                        .pb_1()
                        .gap_1()
                        .border_b_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .child(
                            nsh_base::input()
                                .w_full()
                                .h(px(28.))
                                .px_2()
                                .rounded(px(RADIUS_SM))
                                .bg(INSET)
                                .border_1()
                                .border_color(BORDER)
                                .focus(|s| s.border_color(ACCENT))
                                .text_size(px(11.5))
                                .text_color(TEXT)
                                .placeholder("Filter models…")
                                .value(move || search_query.get())
                                .on_change(move |v: &str| search_query.set(v.to_owned())),
                        )
                        .child(scroll().w_full().max_h(px(180.)).child(dynamic(move || {
                            let q = search_query.get().trim().to_ascii_lowercase();
                            let cur_raw = selected_model();
                            let cur = normalize_selected_model_id(
                                cur_raw.as_deref().unwrap_or(""),
                                &models,
                            )
                            .to_owned();
                            let mut list = view().gap_0p5();
                            if q.is_empty()
                                || "default".contains(&q)
                                || def_row_lbl.to_ascii_lowercase().contains(&q)
                            {
                                let is_def = cur.is_empty();
                                list = list.child(dropdown_option_row(
                                    def_row_lbl.clone(),
                                    is_def,
                                    move || {
                                        on_select_model(None);
                                        search_query.set(String::new());
                                        dropdown_open.set(false);
                                    },
                                ));
                            }
                            let mut matched = 0usize;
                            for opt in &models {
                                let display = if opt.name.trim().is_empty() {
                                    opt.id.clone()
                                } else {
                                    opt.name.clone()
                                };
                                if !q.is_empty()
                                    && !display.to_ascii_lowercase().contains(&q)
                                    && !opt.id.to_ascii_lowercase().contains(&q)
                                {
                                    continue;
                                }
                                matched += 1;
                                let is_sel = cur.eq_ignore_ascii_case(&opt.id);
                                let id_click = opt.id.clone();
                                list =
                                    list.child(dropdown_option_row(display, is_sel, move || {
                                        on_select_model(Some(id_click.clone()));
                                        search_query.set(String::new());
                                        dropdown_open.set(false);
                                    }));
                            }
                            if matched == 0 && !q.is_empty() && !"default".contains(&q) {
                                list = list.child(
                                    view()
                                        .px_2()
                                        .py_1()
                                        .child(muted("No matching models").text_size(px(11.5))),
                                );
                            }
                            list.into_element()
                        })))
                },
            ))
            .into_element()
    })
}

pub(super) fn acp_effort_selector(
    supported_efforts: Vec<String>,
    selected_effort: impl Fn() -> Option<String> + Clone + 'static,
    on_select_effort: impl Fn(Option<String>) + Clone + 'static,
) -> impl IntoElement {
    if supported_efforts.is_empty() {
        return view().into_element();
    }
    let mut row = view().flex_row().flex_wrap().items_center().gap_1();
    {
        let sel_fn = selected_effort.clone();
        let on_sel = on_select_effort.clone();
        row = row.child(compact_segment(
            "Default",
            None,
            move || sel_fn().as_deref().map(str::trim).is_none_or(str::is_empty),
            move |_| on_sel(None),
        ));
    }
    for level in supported_efforts {
        let lbl = format_effort_label(&level);
        let level_cmp = level.trim().to_ascii_lowercase();
        let level_wire = canonical_acp_effort_value(&level_cmp)
            .unwrap_or(level_cmp.as_str())
            .to_owned();
        let sel_fn = selected_effort.clone();
        let on_sel = on_select_effort.clone();
        row = row.child(compact_segment(
            lbl,
            None,
            move || effort_matches_level(sel_fn().as_deref(), &level_cmp),
            move |_| on_sel(Some(level_wire.clone())),
        ));
    }
    view()
        .gap_1()
        .min_w(px(0.))
        .child(muted("Effort").text_size(px(11.5)))
        .child(row)
        .into_element()
}

struct SubMenuOpenGuard(Option<Signal<bool>>);

impl Drop for SubMenuOpenGuard {
    fn drop(&mut self) {
        if let Some(sig) = self.0 {
            let _ = sig.try_set(false);
        }
    }
}

struct OrchestratorRoleConfig {
    is_planner: bool,
    row_label: &'static str,
    candidates: Vec<AcpChoiceOption>,
    explicit_model: Option<String>,
    inherited_model: Option<String>,
    explicit_effort: Option<String>,
    inherited_effort: Option<String>,
    sub_menu_open: Option<Signal<bool>>,
}

/// Native Settings-style Orchestrator role row (Planner or Worker) with flat native
/// `popup_menu` selectors for Model and Effort (no nested scrollbars or nested borders).
fn acp_orchestrator_role_row(
    ui: Ui,
    rt: AcpRuntimeEntry,
    config: OrchestratorRoleConfig,
    on_select_model: impl Fn(Option<String>) + Clone + 'static,
    on_select_effort: impl Fn(Option<String>) + Clone + 'static,
) -> AnyElement {
    let OrchestratorRoleConfig {
        is_planner,
        row_label,
        candidates,
        explicit_model,
        inherited_model,
        explicit_effort,
        inherited_effort,
        sub_menu_open,
    } = config;
    let rt_default_orch = rt.effective_default_orchestrator();
    let rt_role_default_model = rt_default_orch.as_ref().and_then(|o| {
        if is_planner {
            o.planner_model.as_deref()
        } else {
            o.worker_model.as_deref()
        }
    });
    let rt_role_default_effort = rt_default_orch.as_ref().and_then(|o| {
        if is_planner {
            o.planner_effort.as_deref()
        } else {
            o.worker_effort.as_deref()
        }
    });
    let default_model_id = rt_role_default_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_orchestrator_role_model(is_planner));
    let default_model_label = acp_model_display_name(Some(&rt), default_model_id);
    let norm_explicit_model = explicit_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| normalize_selected_model_id(raw, &candidates).to_owned());
    let norm_inherited_model = inherited_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| normalize_selected_model_id(raw, &candidates).to_owned());
    let model_btn_label = match (
        norm_explicit_model.as_deref(),
        norm_inherited_model.as_deref(),
    ) {
        (Some(mid), _) => format!("{} ▾", acp_model_display_name(Some(&rt), mid)),
        (None, Some(inh)) => format!("{} (Bot) ▾", acp_model_display_name(Some(&rt), inh)),
        (None, None) => format!("{default_model_label} (default) ▾"),
    };

    let cand_for_menu = candidates;
    let cur_exp_m = norm_explicit_model.clone();
    let cur_inh_m_label = norm_inherited_model
        .as_deref()
        .map(|inh| acp_model_display_name(Some(&rt), inh));
    let def_model_label_menu = default_model_label;
    let on_m = on_select_model;
    let model_btn = compact_action(
        model_btn_label,
        if norm_explicit_model.is_some() {
            Variant::Secondary
        } else {
            Variant::Quiet
        },
        move |_| {
            use nsh_core::element::desktop::{MenuItem, popup_menu};
            let opts = cand_for_menu.clone();
            let cur_m = cur_exp_m.clone();
            let inh_lbl = cur_inh_m_label.clone();
            let def_lbl = def_model_label_menu.clone();
            let on_pick_m = on_m.clone();
            ui.spawn(async move {
                let mut items = Vec::new();
                let def_base = match inh_lbl.as_deref() {
                    Some(inh) => format!("Default (Bot: {inh})"),
                    None => format!("Default ({def_lbl})"),
                };
                let def_title = if cur_m.is_none() {
                    format!("✓ {def_base}")
                } else {
                    def_base
                };
                let on_clear = on_pick_m.clone();
                items.push(MenuItem::new(def_title).on_select(move || {
                    on_clear(None);
                }));
                items.push(MenuItem::separator());
                for opt in opts {
                    let display = if opt.name.trim().is_empty() {
                        opt.id.clone()
                    } else {
                        opt.name.clone()
                    };
                    let checked = cur_m
                        .as_deref()
                        .is_some_and(|cur| cur.eq_ignore_ascii_case(&opt.id));
                    let title = if checked {
                        format!("✓ {display}")
                    } else {
                        display
                    };
                    let chosen = opt.id.clone();
                    let on_opt = on_pick_m.clone();
                    items.push(MenuItem::new(title).on_select(move || {
                        on_opt(Some(chosen.clone()));
                    }));
                }
                if let Some(sig) = sub_menu_open {
                    sig.set(true);
                }
                let _guard = SubMenuOpenGuard(sub_menu_open);
                popup_menu(items).await;
            });
        },
    );

    let active_model = norm_explicit_model
        .as_deref()
        .or(norm_inherited_model.as_deref())
        .unwrap_or(default_model_id);
    let model_changed_from_parent = match (
        norm_explicit_model.as_deref(),
        norm_inherited_model.as_deref(),
    ) {
        (Some(exp), Some(inh)) => !exp.eq_ignore_ascii_case(inh),
        _ => false,
    };
    let role_efforts = supported_efforts_for_orchestrator_role(&rt, is_planner, Some(active_model));
    let effort_btn = if !role_efforts.is_empty() {
        let valid_exp_e = explicit_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|e| is_effort_supported(&role_efforts, Some(e)))
            .map(str::to_ascii_lowercase);
        let valid_inh_e = if !model_changed_from_parent {
            inherited_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .filter(|e| is_effort_supported(&role_efforts, Some(e)))
                .map(str::to_ascii_lowercase)
        } else {
            None
        };
        let default_eff = rt_role_default_effort
            .filter(|_| {
                norm_explicit_model.is_none()
                    || norm_explicit_model
                        .as_deref()
                        .is_some_and(|m| m.eq_ignore_ascii_case(default_model_id))
            })
            .filter(|e| is_effort_supported(&role_efforts, Some(e)))
            .map(str::to_ascii_lowercase)
            .or_else(|| default_effort_for_acp_model(&rt, active_model));
        let eff_btn_label = match (
            valid_exp_e.as_deref(),
            valid_inh_e.as_deref(),
            default_eff.as_deref(),
        ) {
            (Some(e), _, _) => format!("{} ▾", format_effort_label(e)),
            (None, Some(inh), _) => format!("{} (Bot) ▾", format_effort_label(inh)),
            (None, None, Some(de)) => format!("{} (default) ▾", format_effort_label(de)),
            (None, None, None) => "Default ▾".to_owned(),
        };
        let eff_opts = role_efforts;
        let cur_exp_e = valid_exp_e.clone();
        let cur_inh_e = valid_inh_e;
        let def_eff_menu = default_eff;
        let on_e = on_select_effort;
        compact_action(
            eff_btn_label,
            if valid_exp_e.is_some() {
                Variant::Secondary
            } else {
                Variant::Quiet
            },
            move |_| {
                use nsh_core::element::desktop::{MenuItem, popup_menu};
                let opts = eff_opts.clone();
                let cur_e = cur_exp_e.clone();
                let inh_e = cur_inh_e.clone();
                let def_e = def_eff_menu.clone();
                let on_pick_e = on_e.clone();
                ui.spawn(async move {
                    let mut items = Vec::new();
                    let def_base = if let Some(ie) = inh_e.as_deref() {
                        format!("Default (Bot: {})", format_effort_label(ie))
                    } else if let Some(de) = def_e.as_deref() {
                        format!("Default ({})", format_effort_label(de))
                    } else {
                        "Default".to_owned()
                    };
                    let def_title = if cur_e.is_none() {
                        format!("✓ {def_base}")
                    } else {
                        def_base
                    };
                    let on_clear = on_pick_e.clone();
                    items.push(MenuItem::new(def_title).on_select(move || {
                        on_clear(None);
                    }));
                    items.push(MenuItem::separator());
                    for level in opts {
                        let checked = effort_matches_level(cur_e.as_deref(), &level);
                        let lbl = format_effort_label(&level);
                        let title = if checked { format!("✓ {lbl}") } else { lbl };
                        let chosen = level.clone();
                        let on_opt = on_pick_e.clone();
                        items.push(MenuItem::new(title).on_select(move || {
                            on_opt(Some(chosen.clone()));
                        }));
                    }
                    if let Some(sig) = sub_menu_open {
                        sig.set(true);
                    }
                    let _guard = SubMenuOpenGuard(sub_menu_open);
                    popup_menu(items).await;
                });
            },
        )
        .into_element()
    } else {
        view().into_element()
    };

    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .child(
            view().w(px(50.)).flex_shrink_0().child(
                muted(row_label)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM),
            ),
        )
        .child(model_btn)
        .child(effort_btn)
        .into_element()
}

pub(super) fn acp_orchestrator_sections(
    ui: Ui,
    rt: AcpRuntimeEntry,
    explicit_current: impl Fn() -> Option<OrchestratorConfig> + Clone + 'static,
    inherited_current: impl Fn() -> Option<OrchestratorConfig> + Clone + 'static,
    sub_menu_open: Option<Signal<bool>>,
    on_change: impl Fn(Option<OrchestratorConfig>) + Clone + 'static,
) -> impl IntoElement {
    let planner_candidates = acp_orchestrator_role_models(&rt, true);
    let worker_candidates = acp_orchestrator_role_models(&rt, false);

    dynamic(move || {
        let exp = explicit_current().unwrap_or_default().normalized();
        let inh = inherited_current().unwrap_or_default().normalized();

        let rt_p_m = rt.clone();
        let cur_p_m = explicit_current.clone();
        let inh_p_m = inh.planner_model.clone();
        let on_p_m = on_change.clone();
        let cur_p_e = explicit_current.clone();
        let on_p_e = on_change.clone();

        let rt_w_m = rt.clone();
        let cur_w_m = explicit_current.clone();
        let inh_w_m = inh.worker_model.clone();
        let on_w_m = on_change.clone();
        let cur_w_e = explicit_current.clone();
        let on_w_e = on_change.clone();

        let planner_row = acp_orchestrator_role_row(
            ui,
            rt.clone(),
            OrchestratorRoleConfig {
                is_planner: true,
                row_label: "Planner",
                candidates: planner_candidates.clone(),
                explicit_model: exp.planner_model,
                inherited_model: inh.planner_model,
                explicit_effort: exp.planner_effort,
                inherited_effort: inh.planner_effort,
                sub_menu_open,
            },
            move |next_model| {
                let mut next = cur_p_m().unwrap_or_default();
                next.planner_model = next_model.clone();
                let eff_target = next_model.as_deref().or(inh_p_m.as_deref());
                let supported = supported_efforts_for_orchestrator_role(&rt_p_m, true, eff_target);
                if !is_effort_supported(&supported, next.planner_effort.as_deref()) {
                    next.planner_effort = None;
                }
                on_p_m(next.into_non_empty());
            },
            move |next_eff| {
                let mut next = cur_p_e().unwrap_or_default();
                next.planner_effort = next_eff;
                on_p_e(next.into_non_empty());
            },
        );

        let worker_row = acp_orchestrator_role_row(
            ui,
            rt.clone(),
            OrchestratorRoleConfig {
                is_planner: false,
                row_label: "Worker",
                candidates: worker_candidates.clone(),
                explicit_model: exp.worker_model,
                inherited_model: inh.worker_model,
                explicit_effort: exp.worker_effort,
                inherited_effort: inh.worker_effort,
                sub_menu_open,
            },
            move |next_model| {
                let mut next = cur_w_m().unwrap_or_default();
                next.worker_model = next_model.clone();
                let eff_target = next_model.as_deref().or(inh_w_m.as_deref());
                let supported = supported_efforts_for_orchestrator_role(&rt_w_m, false, eff_target);
                if !is_effort_supported(&supported, next.worker_effort.as_deref()) {
                    next.worker_effort = None;
                }
                on_w_m(next.into_non_empty());
            },
            move |next_eff| {
                let mut next = cur_w_e().unwrap_or_default();
                next.worker_effort = next_eff;
                on_w_e(next.into_non_empty());
            },
        );

        view()
            .gap_1p5()
            .min_w(px(0.))
            .child(planner_row)
            .child(worker_row)
            .into_element()
    })
}
