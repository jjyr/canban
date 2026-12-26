//! Mobile Chat ACP runtime/model/orchestrator quick picker and thread settings sheets.
//!
//! ## Boundary Contracts & Invariants
//! - **Per-host runtime catalog authority**: Every picker and settings sheet resolves ACP runtimes
//!   strictly for the thread's owning `host_id` via `chat_state::acp_runtimes_for_host`, falling
//!   back to preview defaults only when the host catalog is empty. Opening either sheet primes
//!   `ensure_acp_runtimes_for_host` / `refresh_acp_runtimes_for_host` so multi-host model lists
//!   and effort tiers never bleed across machines.
//! - **Serialized thread-config mutations**: Quick-picker selections route through
//!   `turn_engine::dispatch_thread_config_update`, which queues concurrent updates per thread and
//!   defers snapshot refresh until the last in-flight update settles so rapid model/effort taps
//!   cannot race or revert each other.
//! - **Bot vs. conversation routing**: Direct Bot threads and external channel threads route
//!   settings to the bound bot's `MobileSheet::BotSettings` (host-qualified), whereas project
//!   conversations and card threads edit thread-level overrides locally in the thread sheet.
//! - **Offline / gallery parity**: When no RPC dispatcher is attached, archive and config helpers
//!   apply deterministic local snapshot updates so mobile previews and DST simulations behave
//!   identically without network I/O.
use super::{
    MobileSheet, MobileState, MobileTab,
    chats::{ChatThreadViewModel, remote_host_for_entity, resolve_model_display_name},
    chrome::{
        MOBILE_BODY, hairline_divider, hairline_list_inset, mobile_button, mobile_field,
        mobile_footnote, mobile_inline_button, section_header, trigger_haptic,
    },
};
use crate::chats::{
    presenters::qualify_bot_id_for_host,
    state::{self as chat_state, AcpRuntimesState},
    turn_engine,
};
use crate::presenter::*;
use canban_types::{MAIN_BOT_ID, OrchestratorConfig};
use canban_ui_kit::{tokens::*, *};
use nsh_core::{Haptic, prelude::*};
use serde_json::{Value, json};
use std::rc::Rc;

#[derive(Clone, Copy)]
struct QuickPickerScope {
    ui: Ui,
    host: Memo<String>,
    agent: Memo<String>,
}

impl QuickPickerScope {
    fn effective_runtimes(self) -> AcpRuntimesState {
        let cur_host = self.host.get();
        let raw_rt = chat_state::acp_runtimes_for_host(self.ui, &cur_host);
        super::bots::effective_acp_runtimes(&raw_rt)
    }
}

fn acp_runtime_picker_list(
    ui: Ui,
    state: MobileState,
    target_host: Signal<String>,
    selected_agent: Signal<String>,
    on_select: Option<Rc<dyn Fn(String)>>,
    on_open_settings: Option<Rc<dyn Fn()>>,
) -> View {
    let runtimes = computed(move || {
        let cur_host = target_host.get();
        let st = chat_state::acp_runtimes_for_host(ui, &cur_host);
        if st.runtimes.is_empty() {
            AcpRuntimesState::fallback_preview().runtimes
        } else {
            st.runtimes
        }
    });
    view().w_full().gap_1().child(dynamic(move || {
        let entries = runtimes.get();
        let current = selected_agent.get();
        let rows: Vec<AnyElement> = entries
            .into_iter()
            .map(|rt| {
                let rid = rt.id.clone();
                let is_sel = current.eq_ignore_ascii_case(&rid);
                let icon_kind = crate::runtimes::agent_icon(&rt.id);
                let title = if rt.name.trim().is_empty() {
                    rt.id.clone()
                } else {
                    rt.name.clone()
                };
                let detail = if rt.installed {
                    rt.binary.clone()
                } else {
                    format!("{} · Missing", rt.binary)
                };
                let on_select = on_select.clone();
                press_target()
                    .w_full()
                    .min_h(px(52.))
                    .py_2()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .active(|s| s.bg(INSET).opacity(0.72))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2p5()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                icon_tinted(
                                    icon_kind,
                                    if is_sel {
                                        ACCENT
                                    } else if rt.installed {
                                        TEXT
                                    } else {
                                        MUTED
                                    },
                                )
                                .w(px(17.))
                                .h(px(17.))
                                .flex_shrink_0(),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .gap_0p5()
                                    .child(
                                        text(title)
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if is_sel { ACCENT } else { TEXT })
                                            .truncate(),
                                    )
                                    .child(mobile_footnote(detail).truncate()),
                            ),
                    )
                    .children(
                        is_sel.then(|| icon_tinted(Icon::Check, ACCENT).w(px(16.)).h(px(16.))),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if selected_agent.with_untracked(|cur| cur.eq_ignore_ascii_case(&rid)) {
                            return;
                        }
                        selected_agent.set(rid.clone());
                        if let Some(cb) = &on_select {
                            cb(rid.clone());
                        }
                    })
                    .into_element()
            })
            .collect();

        let open_settings_cb = on_open_settings.clone();
        let manage_row = press_target()
            .w_full()
            .min_h(px(44.))
            .py_1p5()
            .flex_row()
            .items_center()
            .justify_between()
            .active(|s| s.opacity(0.72))
            .child(
                text("Agent Runtimes…")
                    .text_size(px(13.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ACCENT),
            )
            .child(icon_tinted(Icon::Forward, ACCENT).w(px(13.)).h(px(13.)))
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                if let Some(cb) = &open_settings_cb {
                    cb();
                }
                state.select_tab(MobileTab::Settings);
            });

        view()
            .w_full()
            .child(hairline_divider())
            .child(hairline_list_inset(rows, 0.0))
            .child(hairline_divider())
            .child(manage_row)
            .into_element()
    }))
}

/// Primes the target host's ACP runtime catalog before opening the quick model/effort sheet so
/// newly viewed remote threads do not display stale or operating-host-only model lists.
pub(super) fn open_quick_model_picker(
    ui: Ui,
    host_id: &str,
    quick_model_picker_open: Signal<bool>,
) {
    chat_state::ensure_acp_runtimes_for_host(ui, host_id);
    quick_model_picker_open.set(true);
}

fn dispatch_mobile_thread_config_update(
    ui: Ui,
    thread_id: String,
    host_id: &str,
    kind: InFlightMutationKind,
    mut params: Value,
    error_prefix: &'static str,
) {
    let host_trimmed = host_id.trim();
    if !host_trimmed.is_empty() && host_trimmed != "local" {
        params["host_id"] = json!(host_trimmed);
    }
    let tid_done = thread_id.clone();
    turn_engine::dispatch_thread_config_update(ui, thread_id, params, kind, move |res| match res {
        Ok(_) => {
            if !turn_engine::is_thread_config_update_in_flight(ui, &tid_done) {
                crate::presenter::refresh(ui);
            }
        }
        Err(err) => ui.notify_error(format!("{error_prefix}: {err}")),
    });
}

fn quick_picker_effort_row(
    scope: QuickPickerScope,
    effective_model_memo: Memo<Option<String>>,
    selected_effort_memo: Memo<Option<String>>,
    inherited_effort_memo: Memo<Option<String>>,
    label: &'static str,
    on_select: Rc<dyn Fn(Option<String>)>,
) -> View {
    let efforts_memo = computed(move || {
        let cur_agent = scope.agent.get();
        let eff_model = effective_model_memo.get();
        let rt_state = scope.effective_runtimes();
        super::bots::supported_effort_options_for_model(&rt_state, &cur_agent, eff_model.as_deref())
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(dynamic(move || {
            let options = efforts_memo.get();
            if options.is_empty() {
                return view().into_element();
            }
            let cur_norm = selected_effort_memo
                .get()
                .as_deref()
                .and_then(super::bots::normalize_effort_value)
                .filter(|c| options.iter().any(|(opt, _)| opt == c))
                .map(str::to_owned);
            let inh_label = inherited_effort_memo
                .get()
                .as_deref()
                .and_then(super::bots::normalize_effort_value)
                .and_then(|c| {
                    options
                        .iter()
                        .find(|(opt, _)| opt == c)
                        .map(|(_, lbl)| lbl.clone())
                })
                .or_else(|| {
                    let cur_agent = scope.agent.get();
                    let eff_model = effective_model_memo.get();
                    let rt_state = scope.effective_runtimes();
                    let rt = rt_state.runtime(&cur_agent)?;
                    let resolved = if label == "PLANNER EFFORT" || label == "WORKER EFFORT" {
                        let is_planner = label == "PLANNER EFFORT";
                        let active_model = eff_model
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let rt_orch = rt.effective_default_orchestrator();
                        let rt_role_model = rt_orch.as_ref().and_then(|o| {
                            if is_planner {
                                o.planner_model.as_deref()
                            } else {
                                o.worker_model.as_deref()
                            }
                        });
                        let rt_role_eff = rt_orch.as_ref().and_then(|o| {
                            if is_planner {
                                o.planner_effort.as_deref()
                            } else {
                                o.worker_effort.as_deref()
                            }
                        });
                        let matches_rt_role = rt_role_model
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .is_none_or(|rm| rm.eq_ignore_ascii_case(active_model));
                        rt_role_eff
                            .filter(|_| matches_rt_role)
                            .map(str::to_owned)
                            .or_else(|| chat_state::default_effort_for_acp_model(rt, active_model))
                    } else {
                        let collapsed = rt
                            .capabilities
                            .as_ref()
                            .map(|c| chat_state::collapse_acp_model_options(&c.models))
                            .unwrap_or_default();
                        let norm_model = eff_model.as_deref().map(|m| {
                            chat_state::normalize_selected_model_id(m, &collapsed).to_owned()
                        });
                        chat_state::resolve_effective_display_effort(
                            Some(rt),
                            norm_model.as_deref(),
                            None,
                        )
                    }?;
                    let canon = super::bots::normalize_effort_value(&resolved)?;
                    options
                        .iter()
                        .find(|(opt, _)| opt == canon)
                        .map(|(_, lbl)| lbl.clone())
                        .or_else(|| {
                            chat_state::reasoning_effort_short_label(Some(&resolved))
                                .map(str::to_owned)
                        })
                });
            let default_label = match inh_label.as_deref() {
                Some(lbl) => format!("Default ({lbl})"),
                None => "Default".to_owned(),
            };

            let mut seg = view()
                .w_full()
                .min_w(px(0.))
                .min_h(px(44.))
                .p_0p5()
                .rounded(px(RADIUS))
                .bg(INSET)
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_0p5();

            let default_active = cur_norm.is_none();
            let on_select_def = on_select.clone();
            seg = seg.child(
                press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .flex_1()
                    .min_w(px(40.))
                    .min_h(px(40.))
                    .h_full()
                    .px_1()
                    .rounded(px(RADIUS))
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(if default_active { SURFACE } else { CLEAR })
                    .active(|s| s.opacity(0.72).scale(0.97))
                    .accessibility_label(Some(SharedString::from("Effort Default")))
                    .child(
                        text(default_label)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if default_active { TEXT } else { MUTED })
                            .truncate(),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if selected_effort_memo.get_untracked().is_some() {
                            on_select_def(None);
                        }
                    }),
            );

            for (canon_val, disp_label) in options {
                let active = cur_norm.as_deref() == Some(canon_val.as_str());
                let val_click = canon_val.clone();
                let on_select_opt = on_select.clone();
                let a11y = format!("Effort {disp_label}");
                seg = seg.child(
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .flex_1()
                        .min_w(px(40.))
                        .min_h(px(40.))
                        .h_full()
                        .px_1()
                        .rounded(px(RADIUS))
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .bg(if active { SURFACE } else { CLEAR })
                        .active(|s| s.opacity(0.72).scale(0.97))
                        .accessibility_label(Some(SharedString::from(a11y)))
                        .child(
                            text(disp_label)
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if active { TEXT } else { MUTED })
                                .truncate(),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            let cur_now = selected_effort_memo
                                .get_untracked()
                                .as_deref()
                                .and_then(super::bots::normalize_effort_value)
                                .map(str::to_owned);
                            if cur_now.as_deref() != Some(val_click.as_str()) {
                                on_select_opt(Some(val_click.clone()));
                            }
                        }),
                );
            }

            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .gap_1p5()
                .child(section_header(label, None))
                .child(seg)
                .into_element()
        }))
}

fn quick_picker_sub_model_dropdown(
    scope: QuickPickerScope,
    selected_model_memo: Memo<String>,
    inherited_model_memo: Memo<Option<String>>,
    is_planner: bool,
    on_select: Rc<dyn Fn(String)>,
) -> View {
    let dropdown_open = signal(false);
    let models_memo = computed(move || {
        let cur_agent = scope.agent.get();
        let rt_state = scope.effective_runtimes();
        super::bots::orchestrator_role_models_for_agent(&rt_state, &cur_agent, is_planner)
    });
    let default_label_memo = computed(move || {
        let cur_agent = scope.agent.get();
        let rt_state = scope.effective_runtimes();
        if let Some(inh_id) = inherited_model_memo
            .get()
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let disp = chat_state::acp_model_display_name(rt_state.runtime(&cur_agent), inh_id);
            format!("Default (Bot: {disp})")
        } else {
            let rt = rt_state.runtime(&cur_agent);
            let rt_orch = rt.and_then(|r| r.effective_default_orchestrator());
            let def_id = rt_orch
                .as_ref()
                .and_then(|o| {
                    if is_planner {
                        o.planner_model.as_deref()
                    } else {
                        o.worker_model.as_deref()
                    }
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| chat_state::default_orchestrator_role_model(is_planner));
            let disp = chat_state::acp_model_display_name(rt, def_id);
            format!("Default ({disp})")
        }
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1p5()
        .child(
            press_target()
                .w_full()
                .min_w(px(0.))
                .min_h(px(44.))
                .px_3()
                .py_2()
                .rounded(px(RADIUS))
                .bg(INSET)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .cursor_pointer()
                .active(|s| s.opacity(0.72))
                .accessibility_label(Some(SharedString::from("Select model")))
                .child(dynamic(move || {
                    let cur = selected_model_memo.get();
                    let cur_trimmed = cur.trim();
                    if cur_trimmed.is_empty() {
                        text(default_label_memo.get())
                            .text_size(px(MOBILE_BODY))
                            .text_color(MUTED)
                            .truncate()
                            .flex_1()
                            .min_w(px(0.))
                            .into_element()
                    } else {
                        let models = models_memo.get();
                        let display = models
                            .iter()
                            .find(|(id, _)| {
                                super::bots::matches_collapsed_model(cur_trimmed, id, &models)
                            })
                            .map(|(_, lbl)| lbl.clone())
                            .unwrap_or_else(|| cur_trimmed.to_owned());
                        text(display)
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .flex_1()
                            .min_w(px(0.))
                            .into_element()
                    }
                }))
                .child(
                    icon_tinted(Icon::ChevronsUpDown, MUTED)
                        .w(px(15.))
                        .h(px(15.))
                        .flex_shrink_0(),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    dropdown_open.update(|v| *v = !*v);
                }),
        )
        .child(when(
            move || dropdown_open.get(),
            move || {
                let on_select = on_select.clone();
                scroll()
                    .w_full()
                    .min_w(px(0.))
                    .max_h(px(180.))
                    .rounded(px(RADIUS))
                    .bg(INSET)
                    .child(dynamic(move || {
                        let models = models_memo.get();
                        let cur = selected_model_memo.get();
                        let mut rows: Vec<AnyElement> = Vec::new();
                        let def_active = cur.trim().is_empty();
                        let def_label = default_label_memo.get();
                        let on_select_def = on_select.clone();
                        rows.push(
                            press_target()
                                .w_full()
                                .min_w(px(0.))
                                .min_h(px(44.))
                                .px_3()
                                .py_1p5()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .cursor_pointer()
                                .active(|s| s.opacity(0.65))
                                .child(
                                    text(def_label)
                                        .text_size(px(14.))
                                        .font_weight(if def_active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if def_active { ACCENT } else { TEXT })
                                        .truncate()
                                        .flex_1()
                                        .min_w(px(0.)),
                                )
                                .children(def_active.then(|| {
                                    icon_tinted(Icon::Check, ACCENT)
                                        .w(px(15.))
                                        .h(px(15.))
                                        .flex_shrink_0()
                                }))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    dropdown_open.set(false);
                                    on_select_def(String::new());
                                })
                                .into_element(),
                        );
                        for (mid, label) in &models {
                            let active = super::bots::matches_collapsed_model(&cur, mid, &models);
                            let mid_click = mid.clone();
                            let on_select_m = on_select.clone();
                            rows.push(
                                press_target()
                                    .w_full()
                                    .min_w(px(0.))
                                    .min_h(px(44.))
                                    .px_3()
                                    .py_1p5()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.65))
                                    .child(
                                        text(label.clone())
                                            .text_size(px(14.))
                                            .font_weight(if active {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if active { ACCENT } else { TEXT })
                                            .truncate()
                                            .flex_1()
                                            .min_w(px(0.)),
                                    )
                                    .children(active.then(|| {
                                        icon_tinted(Icon::Check, ACCENT)
                                            .w(px(15.))
                                            .h(px(15.))
                                            .flex_shrink_0()
                                    }))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        dropdown_open.set(false);
                                        on_select_m(mid_click.clone());
                                    })
                                    .into_element(),
                            );
                        }
                        let mut list = view().w_full().min_w(px(0.));
                        for (idx, row) in rows.into_iter().enumerate() {
                            if idx > 0 {
                                list = list.child(hairline_divider());
                            }
                            list = list.child(row);
                        }
                        list
                    }))
            },
        ))
}

/// Renders the quick model, reasoning-effort, and orchestrator role picker sheet body.
///
/// Reacts to `model` so live snapshot hydration updates effective inherited defaults without
/// resetting the user's filter query, while normalizing legacy `<model>-<effort>` IDs against
/// the thread host's runtime catalog before dispatching overrides.
pub(super) fn quick_model_picker_sheet_body(
    ui: Ui,
    model: Memo<ChatThreadViewModel>,
    open: Signal<bool>,
) -> impl IntoElement {
    let init_host = model.with_untracked(|m| m.host_id.clone());
    chat_state::ensure_acp_runtimes_for_host(ui, &init_host);
    let filter_query = signal(String::new());

    let host_memo = computed(move || model.with(|m| m.host_id.clone()));
    let agent_memo = computed(move || model.with(|m| m.session.agent.clone()));

    let explicit_model_memo = computed(move || {
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (norm_explicit, _) = super::bots::normalize_legacy_model_and_effort(
                m.session.thread_model.as_deref(),
                m.session.thread_effort.as_deref(),
                &rt_state,
                &m.session.agent,
            );
            norm_explicit
        })
    });

    let effective_model_memo = computed(move || model.with(|m| m.session.display_model.clone()));

    let is_orch_memo = computed(move || model.with(|m| m.session.is_orchestrator));

    let explicit_effort_memo = computed(move || {
        if is_orch_memo.get() {
            return None;
        }
        let eff_model = effective_model_memo.get();
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (_, inferred_effort) = super::bots::normalize_legacy_model_and_effort(
                m.session.thread_model.as_deref(),
                m.session.thread_effort.as_deref(),
                &rt_state,
                &m.session.agent,
            );
            super::bots::validated_effort_for_model(
                &rt_state,
                &m.session.agent,
                eff_model.as_deref(),
                inferred_effort.as_deref(),
            )
        })
    });
    let inherited_effort_memo = computed(move || {
        if is_orch_memo.get() {
            return None;
        }
        let eff_model = effective_model_memo.get();
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            super::bots::validated_effort_for_model(
                &rt_state,
                &m.session.agent,
                eff_model.as_deref(),
                m.session.inherited_bot_effort.as_deref(),
            )
        })
    });

    let orch_parts_memo = computed(move || {
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (pm, pe_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_model.as_deref()),
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let inh_pm = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let pe_target = (!pm.is_empty()).then_some(pm.as_str()).or(inh_pm);
            let pe = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                true,
                pe_target,
                pe_raw.as_deref(),
            );
            let (wm, we_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_model.as_deref()),
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let inh_wm = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let we_target = (!wm.is_empty()).then_some(wm.as_str()).or(inh_wm);
            let we = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                false,
                we_target,
                we_raw.as_deref(),
            );
            (pm, pe, wm, we)
        })
    });
    let inherited_orch_parts_memo = computed(move || {
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (inh_pm, inh_pe_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_model.as_deref()),
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let (inh_wm, inh_we_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_model.as_deref()),
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let pm_opt = (!inh_pm.is_empty()).then_some(inh_pm);
            let wm_opt = (!inh_wm.is_empty()).then_some(inh_wm);
            let pe = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                true,
                pm_opt.as_deref(),
                inh_pe_raw.as_deref(),
            );
            let we = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                false,
                wm_opt.as_deref(),
                inh_we_raw.as_deref(),
            );
            (pm_opt, pe, wm_opt, we)
        })
    });
    let planner_model_memo = computed(move || orch_parts_memo.with(|(pm, _, _, _)| pm.clone()));
    let planner_effort_memo = computed(move || orch_parts_memo.with(|(_, pe, _, _)| pe.clone()));
    let worker_model_memo = computed(move || orch_parts_memo.with(|(_, _, wm, _)| wm.clone()));
    let worker_effort_memo = computed(move || orch_parts_memo.with(|(_, _, _, we)| we.clone()));
    let inh_planner_model_memo =
        computed(move || inherited_orch_parts_memo.with(|(pm, _, _, _)| pm.clone()));
    let inh_worker_model_memo =
        computed(move || inherited_orch_parts_memo.with(|(_, _, wm, _)| wm.clone()));
    let inh_planner_effort_memo = computed(move || {
        let exp_m = planner_model_memo.get();
        let inh_m = inh_planner_model_memo.get();
        let changed = !exp_m.trim().is_empty()
            && inh_m
                .as_deref()
                .is_some_and(|im| !im.eq_ignore_ascii_case(exp_m.trim()));
        if changed {
            None
        } else {
            inherited_orch_parts_memo.with(|(_, pe, _, _)| pe.clone())
        }
    });
    let inh_worker_effort_memo = computed(move || {
        let exp_m = worker_model_memo.get();
        let inh_m = inh_worker_model_memo.get();
        let changed = !exp_m.trim().is_empty()
            && inh_m
                .as_deref()
                .is_some_and(|im| !im.eq_ignore_ascii_case(exp_m.trim()));
        if changed {
            None
        } else {
            inherited_orch_parts_memo.with(|(_, _, _, we)| we.clone())
        }
    });
    let planner_eff_model_memo = computed(move || {
        let exp = planner_model_memo.get();
        let t = exp.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
        if let Some(inh) = inh_planner_model_memo.get() {
            return Some(inh);
        }
        if let Some(rt_pm) = model.with(|m| {
            m.session
                .runtime_default_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.clone())
        }) {
            return Some(rt_pm);
        }
        Some(chat_state::default_orchestrator_role_model(true).to_owned())
    });
    let worker_eff_model_memo = computed(move || {
        let exp = worker_model_memo.get();
        let t = exp.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
        if let Some(inh) = inh_worker_model_memo.get() {
            return Some(inh);
        }
        if let Some(rt_wm) = model.with(|m| {
            m.session
                .runtime_default_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.clone())
        }) {
            return Some(rt_wm);
        }
        Some(chat_state::default_orchestrator_role_model(false).to_owned())
    });

    let select_engine: Rc<dyn Fn(String)> = Rc::new(move |rid: String| {
        let m = model.get_untracked();
        if m.session.agent.eq_ignore_ascii_case(&rid) {
            return;
        }
        let kind = InFlightMutationKind::ThreadSettingsUpdate {
            title: None,
            acp_agent: Some(rid.clone()),
            acp_model: Some(None),
            reasoning_effort: Some(None),
            orchestrator: Some(None),
        };
        let params = json!({
            "thread_id": m.thread_id,
            "acp_agent": rid,
            "acp_model": Value::Null,
            "reasoning_effort": Value::Null,
            "orchestrator": Value::Null,
        });
        dispatch_mobile_thread_config_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update engine",
        );
    });

    let select_model: Rc<dyn Fn(Option<String>)> = Rc::new(move |raw_model: Option<String>| {
        let m = model.get_untracked();
        let next_explicit = raw_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &m.host_id);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let next_session = chat_state::resolve_ui_session_config_from_layers(
            canban_types::SessionConfigLayer {
                agent: Some(&m.session.agent),
                model: next_explicit.as_deref(),
                ..Default::default()
            },
            m.session
                .bot_agent
                .as_deref()
                .map(|ba| canban_types::SessionConfigLayer {
                    agent: Some(ba),
                    model: m.session.bot_model.as_deref(),
                    ..Default::default()
                }),
            &rt_state,
        );
        let eff_model = next_session.display_model.clone();
        let is_orch = next_session.is_orchestrator;
        // Only reset an explicit `thread.reasoning_effort` override when it becomes unsupported
        // (or when entering Orchestrator mode); never persist inherited `bot.reasoning_effort`.
        let reset_effort = match m.session.thread_effort.as_deref() {
            Some(explicit_eff) => {
                is_orch
                    || super::bots::validated_effort_for_model(
                        &rt_state,
                        &m.session.agent,
                        eff_model.as_deref(),
                        Some(explicit_eff),
                    )
                    .is_none()
            }
            None => false,
        };
        // Match backend `chat_thread_update_rpc`: clearing `acp_model` to Default or picking
        // any non-orchestrator model clears the thread's own `orchestrator` override.
        let explicit_is_orch = next_explicit
            .as_deref()
            .is_some_and(chat_state::is_any_orchestrator_model_id);
        let clear_orchestrator = !explicit_is_orch;
        let has_efforts = !super::bots::supported_effort_options_for_model(
            &rt_state,
            &m.session.agent,
            eff_model.as_deref(),
        )
        .is_empty();
        if !is_orch && !has_efforts {
            let _ = open.try_set(false);
        }
        let kind = InFlightMutationKind::ThreadSettingsUpdate {
            title: None,
            acp_agent: None,
            acp_model: Some(next_explicit.clone()),
            reasoning_effort: reset_effort.then_some(None),
            orchestrator: clear_orchestrator.then_some(None),
        };
        let mut params = json!({
            "thread_id": m.thread_id,
            "acp_model": match next_explicit.as_deref() {
                Some(v) => json!(v),
                None => Value::Null,
            },
        });
        if reset_effort {
            params["reasoning_effort"] = Value::Null;
        }
        if clear_orchestrator {
            params["orchestrator"] = Value::Null;
        }
        dispatch_mobile_thread_config_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update model",
        );
    });

    let select_effort: Rc<dyn Fn(Option<String>)> = Rc::new(move |raw_effort: Option<String>| {
        let m = model.get_untracked();
        let next_effort = raw_effort
            .as_deref()
            .and_then(super::bots::normalize_effort_value)
            .map(str::to_owned);
        match next_effort.as_deref() {
            None => {
                if m.session.thread_effort.is_none() {
                    return;
                }
            }
            Some(val) => {
                if m.session
                    .thread_effort
                    .as_deref()
                    .and_then(super::bots::normalize_effort_value)
                    == Some(val)
                {
                    return;
                }
            }
        }
        let kind = InFlightMutationKind::ThreadEffort {
            reasoning_effort: next_effort.clone(),
        };
        let params = json!({
            "thread_id": m.thread_id,
            "reasoning_effort": match next_effort.as_deref() {
                Some(v) => json!(v),
                None => Value::Null,
            },
        });
        dispatch_mobile_thread_config_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update effort",
        );
    });

    let apply_orch_patch = move |pm: String, pe: Option<String>, wm: String, we: Option<String>| {
        let m = model.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &m.host_id);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let p_model = {
            let t = pm.trim();
            (!t.is_empty() && !chat_state::is_any_orchestrator_model_id(t)).then(|| t.to_owned())
        };
        let w_model = {
            let t = wm.trim();
            (!t.is_empty() && !chat_state::is_any_orchestrator_model_id(t)).then(|| t.to_owned())
        };
        let inh_pm = m
            .session
            .inherited_bot_orchestrator
            .as_ref()
            .and_then(|o| o.planner_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let inh_wm = m
            .session
            .inherited_bot_orchestrator
            .as_ref()
            .and_then(|o| o.worker_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let p_effort = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &m.session.agent,
            true,
            p_model.as_deref().or(inh_pm),
            pe.as_deref(),
        );
        let w_effort = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &m.session.agent,
            false,
            w_model.as_deref().or(inh_wm),
            we.as_deref(),
        );
        let next_orch = OrchestratorConfig {
            planner_model: p_model,
            planner_effort: p_effort,
            worker_model: w_model,
            worker_effort: w_effort,
        }
        .into_non_empty();
        let kind = InFlightMutationKind::ThreadOrchestrator {
            orchestrator: next_orch.clone(),
        };
        let params = json!({
            "thread_id": m.thread_id,
            "orchestrator": match next_orch.as_ref() {
                Some(cfg) => serde_json::to_value(cfg).unwrap_or(Value::Null),
                None => Value::Null,
            },
        });
        dispatch_mobile_thread_config_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update orchestrator",
        );
    };

    let select_planner_model: Rc<dyn Fn(String)> = Rc::new(move |next_pm: String| {
        let (host_now, agent_now, inh_pm) = model.with_untracked(|m| {
            let inh = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.clone());
            (m.host_id.clone(), m.session.agent.clone(), inh)
        });
        let (_, cur_pe, cur_wm, cur_we) = orch_parts_memo.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &host_now);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let eff_pm = (!next_pm.trim().is_empty())
            .then_some(next_pm.trim())
            .or(inh_pm.as_deref());
        let next_pe = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &agent_now,
            true,
            eff_pm,
            cur_pe.as_deref(),
        );
        apply_orch_patch(next_pm, next_pe, cur_wm, cur_we);
    });
    let select_planner_effort: Rc<dyn Fn(Option<String>)> =
        Rc::new(move |next_pe: Option<String>| {
            let (cur_pm, _, cur_wm, cur_we) = orch_parts_memo.get_untracked();
            apply_orch_patch(cur_pm, next_pe, cur_wm, cur_we);
        });
    let select_worker_model: Rc<dyn Fn(String)> = Rc::new(move |next_wm: String| {
        let (host_now, agent_now, inh_wm) = model.with_untracked(|m| {
            let inh = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.clone());
            (m.host_id.clone(), m.session.agent.clone(), inh)
        });
        let (cur_pm, cur_pe, _, cur_we) = orch_parts_memo.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &host_now);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let eff_wm = (!next_wm.trim().is_empty())
            .then_some(next_wm.trim())
            .or(inh_wm.as_deref());
        let next_we = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &agent_now,
            false,
            eff_wm,
            cur_we.as_deref(),
        );
        apply_orch_patch(cur_pm, cur_pe, next_wm, next_we);
    });
    let select_worker_effort: Rc<dyn Fn(Option<String>)> =
        Rc::new(move |next_we: Option<String>| {
            let (cur_pm, cur_pe, cur_wm, _) = orch_parts_memo.get_untracked();
            apply_orch_patch(cur_pm, cur_pe, cur_wm, next_we);
        });

    let engines_section = {
        let select_engine = select_engine.clone();
        dynamic(move || {
            let cur_host = host_memo.get();
            let cur_agent = agent_memo.get();
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let entries = if rt_state.runtimes.is_empty() {
                AcpRuntimesState::fallback_preview().runtimes
            } else {
                rt_state.runtimes
            };
            let many = entries.len() > 4;
            let mut seg = view()
                .min_h(px(44.))
                .p_0p5()
                .rounded(px(RADIUS))
                .bg(INSET)
                .flex_row()
                .items_center()
                .gap_0p5();
            if !many {
                seg = seg.w_full().min_w(px(0.)).overflow_hidden();
            }

            for rt in entries {
                let rid = rt.id.clone();
                let active = rid.eq_ignore_ascii_case(&cur_agent);
                let selectable = rt.installed || active;
                let ic = crate::runtimes::agent_icon(&rid);
                let rid_click = rid.clone();
                let select_click = select_engine.clone();
                let mut item = press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .min_h(px(40.))
                    .h_full()
                    .px_2p5()
                    .rounded(px(RADIUS))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .bg(if active { SURFACE } else { CLEAR })
                    .disabled(move || !selectable)
                    .disabled_style(|s| s.opacity(0.4))
                    .accessibility_label(Some(SharedString::from(format!("Engine {rid}"))))
                    .child(
                        icon_tinted(ic, if active { TEXT } else { MUTED })
                            .w(px(14.))
                            .h(px(14.))
                            .flex_shrink_0(),
                    )
                    .child(
                        text(rid)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active { TEXT } else { MUTED })
                            .truncate(),
                    );
                if many {
                    item = item.min_w(px(76.)).flex_shrink_0();
                } else {
                    item = item.flex_1().min_w(px(0.));
                }
                if selectable {
                    item = item
                        .cursor_pointer()
                        .active(|s| s.opacity(0.72).scale(0.97));
                }
                seg = seg.child(item.on_press(move |_: &()| {
                    if !selectable {
                        return;
                    }
                    trigger_haptic(Haptic::Selection);
                    select_click(rid_click.clone());
                }));
            }

            if many {
                scroll()
                    .horizontal()
                    .scrollbar(false)
                    .w_full()
                    .child(seg)
                    .into_element()
            } else {
                seg.into_element()
            }
        })
    };

    let effort_or_orch_section = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(when(
            move || is_orch_memo.get(),
            move || {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .gap_3()
                    .child(hairline_divider())
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .gap_1p5()
                            .child(section_header("PLANNER", None))
                            .child(quick_picker_sub_model_dropdown(
                                QuickPickerScope {
                                    ui,
                                    host: host_memo,
                                    agent: agent_memo,
                                },
                                planner_model_memo,
                                inh_planner_model_memo,
                                true,
                                select_planner_model.clone(),
                            ))
                            .child(quick_picker_effort_row(
                                QuickPickerScope {
                                    ui,
                                    host: host_memo,
                                    agent: agent_memo,
                                },
                                planner_eff_model_memo,
                                planner_effort_memo,
                                inh_planner_effort_memo,
                                "PLANNER EFFORT",
                                select_planner_effort.clone(),
                            )),
                    )
                    .child(hairline_divider())
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .gap_1p5()
                            .child(section_header("WORKER", None))
                            .child(quick_picker_sub_model_dropdown(
                                QuickPickerScope {
                                    ui,
                                    host: host_memo,
                                    agent: agent_memo,
                                },
                                worker_model_memo,
                                inh_worker_model_memo,
                                false,
                                select_worker_model.clone(),
                            ))
                            .child(quick_picker_effort_row(
                                QuickPickerScope {
                                    ui,
                                    host: host_memo,
                                    agent: agent_memo,
                                },
                                worker_eff_model_memo,
                                worker_effort_memo,
                                inh_worker_effort_memo,
                                "WORKER EFFORT",
                                select_worker_effort.clone(),
                            )),
                    )
            },
        ))
        .child(when(
            move || !is_orch_memo.get(),
            move || {
                quick_picker_effort_row(
                    QuickPickerScope {
                        ui,
                        host: host_memo,
                        agent: agent_memo,
                    },
                    effective_model_memo,
                    explicit_effort_memo,
                    inherited_effort_memo,
                    "EFFORT",
                    select_effort.clone(),
                )
            },
        ));

    let refresh_loading = computed(move || {
        let h = host_memo.get();
        chat_state::acp_runtimes_for_host(ui, &h).loading
    });
    let refresh_btn = press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_w(px(40.))
        .min_h(px(36.))
        .px_1p5()
        .rounded_full()
        .items_end()
        .justify_center()
        .cursor_pointer()
        .active(|s| s.opacity(0.65).scale(0.94))
        .accessibility_label(Some(SharedString::from("Refresh Models")))
        .child(dynamic(move || {
            if refresh_loading.get() {
                loading_spinner(15., ACCENT).into_element()
            } else {
                icon_tinted(Icon::Refresh, ACCENT)
                    .w(px(15.))
                    .h(px(15.))
                    .into_element()
            }
        }))
        .on_press(move |_: &()| {
            if refresh_loading.get_untracked() {
                return;
            }
            trigger_haptic(Haptic::Selection);
            let h = host_memo.get_untracked();
            super::settings::force_refresh_acp_runtimes_for_host(ui, &h);
        })
        .into_element();

    let model_list_section = {
        let select_model = select_model.clone();
        dynamic(move || {
            let cur_host = host_memo.get();
            let cur_agent = agent_memo.get();
            let cur_explicit = explicit_model_memo.get();
            let bot_def_model = model.with(|m| m.session.bot_model.clone());
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
            let is_loading = raw_rt.loading;
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);

            let models = super::bots::collapsed_models_for_agent(&rt_state, &cur_agent);

            let q_raw = filter_query.get();
            let q_trimmed = q_raw.trim();
            let q_lower = q_trimmed.to_ascii_lowercase();

            let default_label = bot_def_model
                .as_deref()
                .map(|bm| resolve_model_display_name(&cur_agent, bm, &rt_state))
                .filter(|s| !s.is_empty())
                .map(|display| format!("Default (Bot: {display})"))
                .or_else(|| {
                    rt_state
                        .runtime(&cur_agent)
                        .and_then(|r| r.effective_default_model())
                        .map(|cm| resolve_model_display_name(&cur_agent, cm, &rt_state))
                        .filter(|s| !s.is_empty())
                        .map(|display| format!("Default ({display})"))
                })
                .unwrap_or_else(|| "Default".to_owned());

            let show_default =
                q_lower.is_empty() || default_label.to_ascii_lowercase().contains(&q_lower);
            let filtered: Vec<(String, String)> = models
                .iter()
                .filter(|(id, label)| {
                    q_lower.is_empty()
                        || id.to_ascii_lowercase().contains(&q_lower)
                        || label.to_ascii_lowercase().contains(&q_lower)
                })
                .cloned()
                .collect();
            let exact_match = !q_trimmed.is_empty()
                && filtered
                    .iter()
                    .any(|(id, _)| id.eq_ignore_ascii_case(q_trimmed));

            let mut rows: Vec<AnyElement> = Vec::new();
            if show_default {
                let active = cur_explicit.trim().is_empty();
                let select_def = select_model.clone();
                rows.push(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(46.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.65))
                        .child(
                            text(default_label)
                                .text_size(px(MOBILE_BODY))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if active { ACCENT } else { TEXT })
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .children(active.then(|| {
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(16.))
                                .h(px(16.))
                                .flex_shrink_0()
                        }))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_def(None);
                        })
                        .into_element(),
                );
            }

            for (mid, label) in &filtered {
                let active = !cur_explicit.trim().is_empty()
                    && super::bots::matches_collapsed_model(&cur_explicit, mid, &models);
                let mid_click = mid.clone();
                let select_m = select_model.clone();
                rows.push(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(46.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.65))
                        .child(
                            text(label.clone())
                                .text_size(px(MOBILE_BODY))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if active { ACCENT } else { TEXT })
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .children(active.then(|| {
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(16.))
                                .h(px(16.))
                                .flex_shrink_0()
                        }))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_m(Some(mid_click.clone()));
                        })
                        .into_element(),
                );
            }

            if !q_trimmed.is_empty() && !exact_match {
                let custom_id = q_trimmed.to_owned();
                let custom_label = format!("Use \"{custom_id}\"");
                let select_c = select_model.clone();
                rows.push(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(46.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.65))
                        .child(
                            text(custom_label)
                                .text_size(px(MOBILE_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_c(Some(custom_id.clone()));
                        })
                        .into_element(),
                );
            }

            if filtered.is_empty() && q_trimmed.is_empty() && is_loading {
                rows.push(
                    view()
                        .w_full()
                        .min_h(px(44.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(loading_spinner(14., MUTED))
                        .child(text("Loading models…").text_size(px(14.)).text_color(MUTED))
                        .into_element(),
                );
            }

            let mut list = view().w_full().min_w(px(0.));
            for (idx, row) in rows.into_iter().enumerate() {
                if idx > 0 {
                    list = list.child(hairline_divider());
                }
                list = list.child(row);
            }
            list
        })
    };

    view()
        .w_full()
        .min_w(px(0.))
        .gap_4()
        .child(engines_section)
        .child(effort_or_orch_section)
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_2()
                .child(section_header("MODEL", Some(refresh_btn)))
                .child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(42.))
                        .px_3()
                        .rounded(px(RADIUS))
                        .bg(INSET)
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            icon_tinted(Icon::Search, MUTED)
                                .w(px(15.))
                                .h(px(15.))
                                .flex_shrink_0(),
                        )
                        .child(
                            nsh_base::input()
                                .value(move || filter_query.get())
                                .on_change(move |v: &str| filter_query.set(v.to_owned()))
                                .placeholder("Filter models…")
                                .w_full()
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(42.))
                                .py_0()
                                .bg(CLEAR)
                                .text_size(px(MOBILE_BODY))
                                .text_color(TEXT),
                        )
                        .child(when(
                            move || !filter_query.with(String::is_empty),
                            move || {
                                press_target()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded_full()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.65))
                                    .accessibility_label(Some(SharedString::from("Clear filter")))
                                    .child(icon_tinted(Icon::Close, MUTED).w(px(13.)).h(px(13.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        filter_query.set(String::new());
                                    })
                            },
                        )),
                )
                .child(model_list_section),
        )
}

/// Routes the thread header settings button to either the thread override sheet (for
/// conversations and card threads) or the host-qualified `MobileSheet::BotSettings` sheet (for
/// direct Bot and external-channel threads), refreshing the owning host's ACP catalog first.
pub(super) fn open_thread_settings(
    ui: Ui,
    state: MobileState,
    m: &ChatThreadViewModel,
    bot_settings_open: Signal<bool>,
) {
    chat_state::refresh_acp_runtimes_for_host(ui, &m.host_id);
    if m.is_conversation || m.is_task_thread {
        bot_settings_open.set(true);
    } else {
        let bid = m
            .bot_id
            .clone()
            .or_else(|| {
                m.external_channel.as_ref().map(|ext| {
                    ui.snapshot.with_untracked(|s| {
                        qualify_bot_id_for_host(s, &m.host_id, &ext.bound_bot_id)
                    })
                })
            })
            .unwrap_or_else(|| {
                ui.snapshot
                    .with_untracked(|s| qualify_bot_id_for_host(s, &m.host_id, MAIN_BOT_ID))
            });
        state.open_sheet(MobileSheet::BotSettings(bid));
    }
}

/// Archives a conversation from the thread settings sheet, closing the sheet and popping back
/// to the list optimistically.
///
/// Guards against duplicate in-flight mutations on `thread_id` and routes remote threads with
/// explicit `host_id` so multi-host archives commit on the owning host; updates the local
/// snapshot directly in offline/gallery mode.
pub(super) fn archive_conversation(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    open: Signal<bool>,
) {
    trigger_haptic(Haptic::Selection);
    if !ui.has_rpc_dispatcher() {
        let tid = thread_id.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
                t.archived = true;
            }
        });
        let _ = open.try_set(false);
        ui.notify("Conversation archived");
        state.pop();
        return;
    }
    if ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let op_id = ui.begin_in_flight(
        thread_id.clone(),
        InFlightMutationKind::ThreadArchive { archived: true },
    );
    let _ = open.try_set(false);
    state.pop();
    let mut params = json!({ "thread_id": thread_id, "archived": true });
    if let Some(host) = remote_host_for_entity(ui, &thread_id) {
        params["host_id"] = json!(host);
    }
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Conversation archived");
        }
        Err(err) => {
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to archive conversation: {err}")),
            );
        }
    });
}

/// Renders the full conversation/card thread settings sheet (rename, ACP runtime, model,
/// reasoning effort, orchestrator planner/executor roles, and archive).
///
/// Initializes form state from a one-shot untracked snapshot of the thread's host catalog so
/// mid-edit background snapshot refreshes do not clobber unsaved selections.
pub(super) fn thread_settings_sheet_body(
    ui: Ui,
    state: MobileState,
    m: ChatThreadViewModel,
    open: Signal<bool>,
) -> impl IntoElement {
    let thread_host = m.host_id.clone();
    chat_state::ensure_acp_runtimes_for_host(ui, &thread_host);
    let target_host = signal(thread_host.clone());
    let (
        initial_model,
        initial_effort,
        init_planner_model,
        init_planner_effort,
        init_worker_model,
        init_worker_effort,
    ) = {
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &thread_host);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let (norm_model, norm_effort) = super::bots::normalize_legacy_model_and_effort(
            m.session.explicit_or_bot_model.as_deref(),
            m.session.configured_effort.as_deref(),
            &rt_state,
            &m.session.agent,
        );
        let valid_effort = super::bots::validated_effort_for_model(
            &rt_state,
            &m.session.agent,
            (!norm_model.is_empty()).then_some(norm_model.as_str()),
            norm_effort.as_deref(),
        );
        let (pm, pe_raw) = super::bots::normalize_legacy_model_and_effort(
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.as_deref()),
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.planner_effort.as_deref()),
            &rt_state,
            &m.session.agent,
        );
        let pe = super::bots::validated_effort_for_model(
            &rt_state,
            &m.session.agent,
            (!pm.is_empty()).then_some(pm.as_str()),
            pe_raw.as_deref(),
        );
        let (wm, we_raw) = super::bots::normalize_legacy_model_and_effort(
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.as_deref()),
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.worker_effort.as_deref()),
            &rt_state,
            &m.session.agent,
        );
        let we = super::bots::validated_effort_for_model(
            &rt_state,
            &m.session.agent,
            (!wm.is_empty()).then_some(wm.as_str()),
            we_raw.as_deref(),
        );
        (norm_model, valid_effort, pm, pe, wm, we)
    };
    let title_sig = signal(m.title.clone());
    let agent_sig = signal(m.session.agent.clone());
    let model_sig = signal(initial_model);
    let effort_sig: Signal<Option<String>> = signal(initial_effort);
    let planner_model_sig = signal(init_planner_model);
    let planner_effort_sig: Signal<Option<String>> = signal(init_planner_effort);
    let worker_model_sig = signal(init_worker_model);
    let worker_effort_sig: Signal<Option<String>> = signal(init_worker_effort);
    let err_sig = signal(String::new());
    let confirm_delete = signal(false);

    let thread_id = m.thread_id.clone();

    let close_all = Rc::new(move || {
        let _ = open.try_set(false);
        let _ = ui.chats.drawer_open.try_set(false);
    });

    let is_task_thread = m.is_task_thread;
    if !m.is_conversation && !is_task_thread {
        return view().into_element();
    }

    let tid_save = thread_id.clone();
    let tid_archive = thread_id.clone();
    let tid_del = thread_id.clone();
    let close_save = close_all.clone();
    let close_for_rt = close_all.clone();
    let close_del = close_all;

    let save_conv = move || {
        let new_title = title_sig.get_untracked().trim().to_owned();
        if !is_task_thread && new_title.is_empty() {
            return;
        }
        let new_agent = agent_sig.get_untracked().trim().to_owned();
        let new_model = model_sig.get_untracked().trim().to_owned();
        let host_now = target_host.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &host_now);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let new_model_opt = (!new_model.is_empty()).then_some(new_model.as_str());
        let is_orch = chat_state::resolve_ui_session_config_from_layers(
            canban_types::SessionConfigLayer {
                agent: Some(&new_agent),
                model: new_model_opt,
                ..Default::default()
            },
            None,
            &rt_state,
        )
        .is_orchestrator;
        let new_effort = if is_orch {
            None
        } else {
            super::bots::validated_effort_for_model(
                &rt_state,
                &new_agent,
                new_model_opt,
                effort_sig.get_untracked().as_deref(),
            )
        };
        let new_orch = if is_orch {
            super::bots::build_orchestrator_config(
                &rt_state,
                &new_agent,
                &planner_model_sig.get_untracked(),
                planner_effort_sig.get_untracked().as_deref(),
                &worker_model_sig.get_untracked(),
                worker_effort_sig.get_untracked().as_deref(),
            )
        } else {
            None
        };
        trigger_haptic(Haptic::Selection);
        err_sig.set(String::new());

        let prev_fields = ui.snapshot.with_untracked(|s| {
            s.chat_threads.iter().find(|t| t.id == tid_save).map(|t| {
                (
                    t.title.clone(),
                    t.acp_agent.clone(),
                    t.acp_model.clone(),
                    t.reasoning_effort.clone(),
                    t.orchestrator.clone(),
                )
            })
        });
        let next_agent_opt = (!new_agent.is_empty()).then_some(new_agent.clone());
        let next_model_opt = (!new_model.is_empty()).then_some(new_model.clone());
        let tid_opt = tid_save.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_opt) {
                if !is_task_thread {
                    t.title = new_title.clone();
                }
                if next_agent_opt.is_some() {
                    t.acp_agent = next_agent_opt.clone();
                }
                t.acp_model = next_model_opt.clone();
                t.reasoning_effort = new_effort.clone();
                t.orchestrator = new_orch.clone();
            }
        });
        close_save();

        if !ui.has_rpc_dispatcher() {
            return;
        }

        if ui.is_entity_pending_untracked(&tid_save) {
            return;
        }
        let op_id = (!is_task_thread).then(|| {
            ui.begin_in_flight(
                tid_save.clone(),
                InFlightMutationKind::ThreadRename {
                    title: new_title.clone(),
                },
            )
        });
        let mut params = json!({
            "thread_id": tid_save,
            "acp_model": if new_model.is_empty() { Value::Null } else { json!(new_model) },
            "reasoning_effort": match new_effort {
                Some(v) => json!(v),
                None => Value::Null,
            },
            "orchestrator": match new_orch {
                Some(cfg) => serde_json::to_value(&cfg).unwrap_or(Value::Null),
                None => Value::Null,
            },
        });
        if !is_task_thread {
            params["title"] = json!(new_title);
        }
        if !new_agent.is_empty() {
            params["acp_agent"] = json!(new_agent);
        }
        if let Some(host) = remote_host_for_entity(ui, &tid_save) {
            params["host_id"] = json!(host);
        }
        let tid_rollback = tid_save.clone();
        dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
            Ok(_) => {
                if let Some(id) = op_id {
                    ui.finish_in_flight(id, true, None);
                }
                crate::presenter::refresh(ui);
            }
            Err(err) => {
                if let Some((pt, pa, pm, pe, po)) = prev_fields {
                    ui.snapshot.update(|s| {
                        if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_rollback) {
                            t.title = pt;
                            t.acp_agent = pa;
                            t.acp_model = pm;
                            t.reasoning_effort = pe;
                            t.orchestrator = po;
                        }
                    });
                }
                if let Some(id) = op_id {
                    ui.finish_in_flight(
                        id,
                        false,
                        Some(format!("Failed to update conversation: {err}")),
                    );
                } else {
                    ui.notify_error(format!("Failed to update conversation: {err}"));
                }
            }
        });
    };

    view()
        .w_full()
        .min_w(px(0.))
        .gap_4()
        .child(when(
            move || !err_sig.with(String::is_empty),
            move || notice(move || err_sig.get(), Tone::Danger),
        ))
        .child(when(
            move || !is_task_thread,
            move || {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_1p5()
                    .child(section_header("TITLE", None))
                    .child(mobile_field(title_sig, "Conversation title"))
            },
        ))
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(section_header("ENGINE", None))
                .child(acp_runtime_picker_list(
                    ui,
                    state,
                    target_host,
                    agent_sig,
                    Some(Rc::new(move |next_agent: String| {
                        let host_now = target_host.get_untracked();
                        model_sig.set(String::new());
                        super::bots::reconcile_effort_signal_for_host(
                            ui,
                            &host_now,
                            &next_agent,
                            "",
                            effort_sig,
                        );
                        planner_model_sig.set(String::new());
                        planner_effort_sig.set(None);
                        worker_model_sig.set(String::new());
                        worker_effort_sig.set(None);
                    })),
                    Some(close_for_rt),
                )),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(section_header("MODEL", None))
                .child(super::bots::searchable_model_dropdown(
                    ui,
                    target_host,
                    agent_sig,
                    model_sig,
                    effort_sig,
                    false,
                )),
        )
        .child(super::bots::model_effort_or_orchestrator_section(
            ui,
            super::bots::MobileAcpFormSignals {
                base: super::bots::MobileAcpSelectionSignals {
                    target_host,
                    agent: agent_sig,
                    model: model_sig,
                    effort: effort_sig,
                },
                planner_model: planner_model_sig,
                planner_effort: planner_effort_sig,
                worker_model: worker_model_sig,
                worker_effort: worker_effort_sig,
            },
            true,
        ))
        .child(
            mobile_button("Save", Variant::Primary, move |_| save_conv())
                .disabled(move || !is_task_thread && title_sig.with(|s| s.trim().is_empty())),
        )
        .child(when(
            move || !is_task_thread,
            move || {
                let tid_archive = tid_archive.clone();
                let tid_del = tid_del.clone();
                let close_del = close_del.clone();
                view()
                    .w_full()
                    .min_w(px(0.))
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child({
                        let tid_arch_dis = tid_archive.clone();
                        mobile_inline_button("Archive", Variant::Secondary, move |_| {
                            archive_conversation(ui, state, tid_archive.clone(), open);
                        })
                        .disabled(move || ui.is_entity_pending(&tid_arch_dis))
                    })
                    .child(dynamic(move || {
                        if confirm_delete.get() {
                            let tid_d = tid_del.clone();
                            let tid_d_dis = tid_del.clone();
                            let close_d = close_del.clone();
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(mobile_inline_button("Cancel", Variant::Quiet, move |_| {
                                    confirm_delete.set(false)
                                }))
                                .child(
                                    mobile_inline_button(
                                        "Confirm Delete",
                                        Variant::Danger,
                                        move |_| {
                                            if !ui.has_rpc_dispatcher() {
                                                let tid_local = tid_d.clone();
                                                ui.snapshot.update(|s| {
                                                    s.chat_threads.retain(|t| t.id != tid_local);
                                                });
                                                close_d();
                                                ui.notify("Conversation deleted");
                                                state.pop();
                                                return;
                                            }
                                            if ui.is_entity_pending_untracked(&tid_d) {
                                                return;
                                            }
                                            let op_id = ui.begin_in_flight(
                                                tid_d.clone(),
                                                InFlightMutationKind::ThreadDelete,
                                            );
                                            close_d();
                                            state.pop();
                                            let mut params = json!({ "thread_id": tid_d });
                                            if let Some(host) = remote_host_for_entity(ui, &tid_d) {
                                                params["host_id"] = json!(host);
                                            }
                                            let tid_done = tid_d.clone();
                                            dispatch_complete_concurrent(
                                                ui,
                                                "chat.thread.delete",
                                                params,
                                                move |res| match res {
                                                    Ok(_) => {
                                                        turn_engine::clear_thread_turn_state(
                                                            ui, &tid_done,
                                                        );
                                                        ui.finish_in_flight(op_id, true, None);
                                                        ui.notify("Conversation deleted");
                                                    }
                                                    Err(err) => {
                                                        let _ = err_sig.try_set(err.clone());
                                                        ui.finish_in_flight(
                                                            op_id,
                                                            false,
                                                            Some(format!(
                                                                "Failed to delete conversation: {err}"
                                                            )),
                                                        );
                                                    }
                                                },
                                            );
                                        },
                                    )
                                    .disabled(move || ui.is_entity_pending(&tid_d_dis)),
                                )
                                .into_element()
                        } else {
                            let tid_del_btn_dis = tid_del.clone();
                            mobile_inline_button("Delete", Variant::Danger, move |_| {
                                confirm_delete.set(true);
                            })
                            .disabled(move || ui.is_entity_pending(&tid_del_btn_dis))
                            .into_element()
                        }
                    }))
            },
        ))
        .into_element()
}
