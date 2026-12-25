use super::state::{
    self, AcpChoiceOption, AcpRuntimeEntry, AcpRuntimesState, ChatImageAttachment, DrawerTab,
    QueuedChatMessage,
};
use crate::files::sidebar::WorkbenchTab;
use crate::presenter::Ui;
use canban_types::{
    ActionCard, ActionCardOption, ChannelPlatform, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ExternalChannelMeta, GLOBAL_PROJECT_ID, OrchestratorConfig, PendingAction,
    PendingActionStatus, ResolvedSessionConfig, RichEmbed,
};
use canban_ui_kit::{markdown::MarkdownInput, tokens::*, *};
use nsh_core::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const FEED_MAX_WIDTH: f32 = 760.;
const GROUP_WINDOW_MS: u64 = 300_000;

#[derive(Clone, PartialEq, Eq)]
struct ComposerModelPicker {
    host_id: String,
    thread_id: String,
    session: ResolvedSessionConfig,
    bot_default_label: String,
    pill_label: String,
}

#[derive(Clone, PartialEq, Eq)]
struct TaskHeaderContext {
    card_id: String,
    card_number: u64,
    stage_name: String,
    pr_number: Option<u64>,
    attention_tooltip: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct HeaderModel {
    thread_id: String,
    host_id: String,
    host_name: Option<String>,
    host_offline: bool,
    title: String,
    conv_title: String,
    has_bot: bool,
    is_conversation: bool,
    task_context: Option<TaskHeaderContext>,
    external_channel: Option<ExternalChannelMeta>,
    bound_bot_label: Option<String>,
    drawer_open: bool,
}

#[derive(Clone, PartialEq)]
struct FeedModel {
    thread_id: String,
    bot_id: Option<String>,
    task_card_id: Option<String>,
    is_main: bool,
    is_conversation: bool,
    bot_display_name: String,
    empty_meta: String,
    bot_enabled: bool,
    bot_names: BTreeMap<String, String>,
    main_name: String,
    messages: Vec<ChatMessage>,
    pending_actions: Vec<PendingAction>,
    loading: bool,
    initialized: bool,
    error: String,
    has_acp_runtime: bool,
    installed_runtime_count: usize,
    has_projects: bool,
    has_schedules: bool,
    has_open_needs: bool,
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

fn build_header_model(ui: Ui) -> HeaderModel {
    let thread_id = ui.chats.selected_thread.get();
    let drawer_open = ui.chats.drawer_open.get();
    let hosts = ui.hosts.get();
    let host_id = ui.snapshot.with(|snap| {
        if let Some(b) = state::bot_for_thread(snap, &thread_id) {
            snap.host_of(&b.id).to_owned()
        } else if !thread_id.is_empty() {
            snap.host_of(&thread_id).to_owned()
        } else {
            state::operating_host_id(&hosts, snap)
        }
    });
    ui.snapshot.with(|snap| {
        let thread = snap.chat_threads.iter().find(|t| t.id == thread_id);
        let task_card = state::card_for_thread(snap, &thread_id);
        let is_task_thread =
            task_card.is_some() || state::card_id_for_thread(snap, &thread_id).is_some();
        let task_context = task_card.map(|card| {
            let stage_name = snap
                .projects
                .iter()
                .find(|p| p.id == card.project_id)
                .and_then(|p| p.workflow.stages.iter().find(|st| st.id == card.stage))
                .map(|st| st.name.clone())
                .unwrap_or_else(|| card.stage.clone());
            TaskHeaderContext {
                card_id: card.id.clone(),
                card_number: card.number,
                stage_name,
                pr_number: card.pull_request.as_ref().map(|pr| pr.number),
                attention_tooltip: crate::components::activity::task_needs_attention(snap, card),
            }
        });
        let is_conversation = !is_task_thread
            && (thread.is_some_and(|t| t.owner.is_conversation())
                || state::strip_host_prefix(&thread_id).starts_with("thread:conv-"));
        let external_channel = thread.and_then(|t| t.external_channel.clone());
        let bot = state::bot_for_thread(snap, &thread_id);
        let is_main = !is_conversation
            && !is_task_thread
            && external_channel.is_none()
            && (state::is_main_thread_id(&thread_id)
                || bot.as_ref().is_some_and(state::is_main_bot));
        let has_bot = !is_conversation && !is_task_thread && (is_main || bot.is_some());
        let is_multi_host = state::is_multi_host_workspace(snap, &hosts);
        let host_offline = state::is_host_offline(snap, &hosts, &host_id);
        let show_host_badge = host_offline
            || (is_multi_host
                && !is_conversation
                && !is_task_thread
                && (has_bot || external_channel.is_some()));
        let host_name = show_host_badge
            .then(|| state::resolve_host_display_name(snap, &hosts, &host_id))
            .filter(|s| !s.trim().is_empty());

        let bound_bot_label = external_channel.as_ref().map(|ext| {
            if let Some(handle) = ext
                .account_handle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                format!("@{}", handle.trim_start_matches('@'))
            } else if let Some(b) = &bot {
                state::bot_display_name(b)
            } else {
                ext.bound_bot_id.clone()
            }
        });

        let (title, conv_title) = if let Some(card) = task_card {
            let task_title = if !card.title.trim().is_empty() {
                card.title.clone()
            } else if let Some(t) = thread.filter(|t| !t.title.trim().is_empty()) {
                t.title.clone()
            } else {
                format!("Task #{}", card.number)
            };
            (task_title.clone(), task_title)
        } else if let Some(ext) = &external_channel {
            let chat_name = ext
                .chat_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    thread
                        .map(|t| t.title.trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| "External chat".to_owned());
            (chat_name.clone(), chat_name)
        } else if is_conversation {
            if let Some(t) = thread {
                let raw_title = if t.title.trim().is_empty() {
                    "New conversation".to_owned()
                } else {
                    t.title.clone()
                };
                let group_label = match state::conversation_project_id(t) {
                    Some(ref pid) if state::is_global_project(pid) => {
                        state::general_display_name(snap, snap.host_of(&t.id))
                    }
                    Some(ref pid) => snap.project_display_name(pid),
                    None => state::general_display_name(snap, snap.host_of(&t.id)),
                };
                (format!("{group_label} / {raw_title}"), raw_title)
            } else {
                ("Conversation".to_owned(), "Conversation".to_owned())
            }
        } else if is_main {
            let name = bot
                .as_ref()
                .map(state::bot_display_name)
                .or_else(|| {
                    snap.bots
                        .iter()
                        .find(|b| state::is_main_bot(b) && snap.host_of(&b.id) == host_id)
                        .map(state::bot_display_name)
                })
                .unwrap_or_else(|| "Bot".to_owned());
            (name, String::new())
        } else if let Some(b) = &bot {
            (state::bot_display_name(b), String::new())
        } else if let Some(t) = thread {
            (t.title.clone(), t.title.clone())
        } else {
            ("Chats".to_owned(), String::new())
        };

        HeaderModel {
            thread_id,
            host_id,
            host_name,
            host_offline,
            title,
            conv_title,
            has_bot,
            is_conversation,
            task_context,
            external_channel,
            bound_bot_label,
            drawer_open,
        }
    })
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

fn normalize_inline_text(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn streaming_pulse_dots() -> impl IntoElement {
    let reduced = canban_ui_kit::motion::reduced();
    let mut row = view()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .flex_shrink_0()
        .pointer_events(PointerEvents::None);
    let phase = (!reduced).then(|| {
        let sig = signal(0u32);
        let tick = set_interval(Duration::from_millis(280), move || {
            if let Some(p) = sig.try_get() {
                let _ = sig.try_set((p + 1) % 3);
            }
        });
        cleanup(move || drop(tick));
        sig
    });
    for idx in 0..3u32 {
        let dot = view()
            .w(px(5.))
            .h(px(5.))
            .rounded(px(2.5))
            .bg(ACCENT)
            .flex_shrink_0();
        if let Some(phase_sig) = phase {
            row = row.child(dot.opacity(move || match (phase_sig.get() + idx) % 3 {
                0 => 1.0_f32,
                1 => 0.45_f32,
                _ => 0.22_f32,
            }));
        } else {
            row = row.child(dot.opacity(0.85));
        }
    }
    row
}

fn streaming_indicator_footer(
    ui: Ui,
    streaming_state: Memo<Option<(String, u64)>>,
) -> impl IntoElement {
    let initial_started =
        streaming_state.with_untracked(|s| s.as_ref().map(|(_, t)| *t).unwrap_or(0));
    let elapsed_text = signal(if initial_started > 0 {
        state::format_elapsed_streaming(initial_started, ui.now_ms())
    } else {
        String::new()
    });
    let elapsed_timer = set_interval(Duration::from_millis(200), move || {
        let started_at =
            streaming_state.with_untracked(|s| s.as_ref().map(|(_, t)| *t).unwrap_or(0));
        let next = if started_at > 0 {
            state::format_elapsed_streaming(started_at, ui.now_ms())
        } else {
            String::new()
        };
        let _ = elapsed_text.try_set(next);
    });
    cleanup(move || drop(elapsed_timer));

    view()
        .self_start()
        .max_w(Percentage(1.0))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .tooltip(
            hint_tooltip(move || {
                streaming_state.with(|s| {
                    s.as_ref()
                        .map(|(phase, _)| normalize_inline_text(phase))
                        .unwrap_or_default()
                })
            })
            .placement(Placement::Top),
        )
        .child(streaming_pulse_dots())
        .child(
            text(move || {
                streaming_state.with(|s| {
                    s.as_ref()
                        .map(|(phase, _)| normalize_inline_text(phase))
                        .unwrap_or_default()
                })
            })
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(MUTED)
            .flex_1()
            .min_w(px(0.))
            .truncate(),
        )
        .child(
            text(move || elapsed_text.get())
                .font_family(MONO_FONT)
                .tabular_nums()
                .text_size(px(11.))
                .text_color(MUTED)
                .opacity(0.75)
                .flex_shrink_0(),
        )
}

fn acp_runtime_dropdown_pill(
    ui: Ui,
    picker: Memo<Option<ComposerModelPicker>>,
) -> impl IntoElement {
    let open = ui.chats.acp_picker_open;
    let trigger = press_target()
        .h(px(28.))
        .px_2()
        .rounded(px(6.))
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
        .open(move || Some(open.get()))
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
                }
                open.set(*next);
                if *next
                    && let Some(host_id) =
                        picker.with_untracked(|p| p.as_ref().map(|m| m.host_id.clone()))
                {
                    state::refresh_acp_runtimes_for_host(ui, &host_id);
                }
            }
        })
        .trigger(trigger)
        .child(when(
            move || open.get(),
            move || acp_runtime_popover_body(ui, picker, open, sub_menu_open),
        ))
}

fn acp_runtime_popover_body(
    ui: Ui,
    picker: Memo<Option<ComposerModelPicker>>,
    open: Signal<bool>,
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
            let _ = open.try_set(false);
        },
    );

    let search_query = signal(String::new());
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
        .rounded(px(8.))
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
                                .rounded(px(6.))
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
                                        .rounded(px(2.5))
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
                                .rounded(px(5.))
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
                        .w_full()
                        .h(px(26.))
                        .px_2()
                        .rounded(px(5.))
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
            },
        ))
        // Scrollable model list (natural height up to max_h; no flex_1 collapse)
        .child(scroll().w_full().max_h(px(210.)).child(dynamic(move || {
            let Some(p) = picker.get() else {
                return view().into_element();
            };
            let raw_rt = state::acp_runtimes_for_host(ui, &p.host_id);
            let is_loading = raw_rt.loading;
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

            let mut rows = view().w_full().px_1p5().pb_1p5().gap_0p5();
            if default_matches {
                let tid_def = p.thread_id.clone();
                let eff_default_model =
                    p.session.bot_model.as_deref().or_else(|| {
                        active_runtime.and_then(AcpRuntimeEntry::effective_default_model)
                    });
                let keep_open_for_default = (supports_orch
                    && eff_default_model.is_some_and(state::is_any_orchestrator_model_id))
                    || active_runtime.is_some_and(|rt| {
                        !supported_efforts_for_acp_model(rt, eff_default_model).is_empty()
                    });
                rows = rows.child(dropdown_option_row(
                    default_label,
                    is_default_model,
                    move || {
                        if !keep_open_for_default {
                            open.set(false);
                        }
                        if !is_default_model {
                            state::update_conversation(
                                ui,
                                tid_def.clone(),
                                None,
                                None,
                                None,
                                Some(None),
                            );
                        }
                    },
                ));
            }

            let mut matched = 0usize;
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
                matched += 1;
                let is_sel = !is_default_model && current_explicit.eq_ignore_ascii_case(&m.id);
                let tid = p.thread_id.clone();
                let mid = m.id.clone();
                let keep_open = (supports_orch && state::is_any_orchestrator_model_id(&mid))
                    || active_runtime.is_some_and(|rt| {
                        !supported_efforts_for_acp_model(rt, Some(&mid)).is_empty()
                    });
                rows = rows.child(dropdown_option_row(display, is_sel, move || {
                    if !keep_open {
                        open.set(false);
                    }
                    if !is_sel {
                        state::update_conversation(
                            ui,
                            tid.clone(),
                            None,
                            None,
                            None,
                            Some(Some(mid.clone())),
                        );
                    }
                }));
            }

            if models_list.is_empty() && is_loading {
                rows = rows.child(
                    view()
                        .px_2()
                        .py_1()
                        .child(muted("Loading models…").text_size(px(11.5))),
                );
            } else if matched == 0 && !q.is_empty() && !default_matches {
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
                        .rounded(px(5.))
                        .hover(|s| s.bg(INSET))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .on_press(move || {
                            open.set(false);
                            ui.open_settings_section("agents");
                        })
                        .child(muted("Agent Runtimes…").text_size(px(12.)))
                        .child(muted("›").text_size(px(13.))),
                ),
        )
}

fn conversation_menu_button(ui: Ui, thread_id: String, conv_title: String) -> impl IntoElement {
    let open = ui.chats.conv_menu_open;
    let trigger = press_target()
        .w(px(26.))
        .h(px(26.))
        .rounded(px(6.))
        .items_center()
        .justify_center()
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .accessibility_label("Conversation actions")
        .child(icon_tinted(Icon::More, MUTED).w(px(14.)).h(px(14.)));

    let tid_body = thread_id.clone();
    let title_body = conv_title.clone();

    nsh_base::popover()
        .open(move || Some(open.get()))
        .placement(Placement::Bottom)
        .align(Align::End)
        .offset(px(6.))
        .margin(px(8.))
        .popup_class(motion::POPUP_CLASS)
        .popup_starting_class(motion::POPUP_STARTING_CLASS)
        .popup_ending_class(motion::POPUP_ENDING_CLASS)
        .on_open_change(move |e: &nsh_base::PopoverEvent| {
            if let nsh_base::PopoverEvent::OpenChange(next, _) = e {
                open.set(*next);
            }
        })
        .trigger(trigger)
        .child(when(
            move || open.get(),
            move || {
                let tid_rename = tid_body.clone();
                let title_rename = title_body.clone();
                let tid_archive = tid_body.clone();
                let tid_delete = tid_body.clone();
                let confirm_delete = signal(false);
                view()
                    .w(px(164.))
                    .p_1p5()
                    .bg(ELEVATED)
                    .border_1()
                    .border_color(BORDER)
                    .shadow_lg()
                    .rounded(px(8.))
                    .gap_0p5()
                    .child(
                        press_target()
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(px(5.))
                            .hover(|s| s.bg(INSET))
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .on_press(move || {
                                state::open_rename_conversation(
                                    ui,
                                    tid_rename.clone(),
                                    title_rename.clone(),
                                );
                            })
                            .child(icon_tinted(Icon::Edit, MUTED).w(px(13.)).h(px(13.)))
                            .child(label("Rename").text_size(px(12.5))),
                    )
                    .child(
                        press_target()
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(px(5.))
                            .hover(|s| s.bg(INSET))
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .on_press(move || {
                                open.set(false);
                                state::update_conversation(
                                    ui,
                                    tid_archive.clone(),
                                    None,
                                    Some(true),
                                    None,
                                    None,
                                );
                            })
                            .child(icon_tinted(Icon::Archive, MUTED).w(px(13.)).h(px(13.)))
                            .child(label("Archive").text_size(px(12.5))),
                    )
                    .child(view().my_0p5().border_t_1().border_color(BORDER))
                    .child(dynamic(move || {
                        let tid_del = tid_delete.clone();
                        if confirm_delete.get() {
                            view()
                                .gap_0p5()
                                .child(
                                    press_target()
                                        .w_full()
                                        .px_2()
                                        .py_1p5()
                                        .rounded(px(5.))
                                        .bg(DANGER_SURFACE)
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .on_press(move || {
                                            confirm_delete.set(false);
                                            open.set(false);
                                            state::delete_conversation(ui, tid_del.clone());
                                        })
                                        .child(
                                            icon_tinted(Icon::Close, DANGER).w(px(13.)).h(px(13.)),
                                        )
                                        .child(
                                            label("Confirm Delete")
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(DANGER),
                                        ),
                                )
                                .child(
                                    press_target()
                                        .w_full()
                                        .px_2()
                                        .py_1p5()
                                        .rounded(px(5.))
                                        .hover(|s| s.bg(INSET))
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .on_press(move || confirm_delete.set(false))
                                        .child(muted("Cancel").text_size(px(12.5))),
                                )
                                .into_element()
                        } else {
                            press_target()
                                .w_full()
                                .px_2()
                                .py_1p5()
                                .rounded(px(5.))
                                .hover(|s| s.bg(DANGER_SURFACE))
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .on_press(move || confirm_delete.set(true))
                                .child(icon_tinted(Icon::Close, DANGER).w(px(13.)).h(px(13.)))
                                .child(label("Delete").text_size(px(12.5)).text_color(DANGER))
                                .into_element()
                        }
                    }))
            },
        ))
}

fn dropdown_option_row(
    title: impl Into<SharedString>,
    selected: bool,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let title: SharedString = title.into();
    press_target()
        .w_full()
        .px_2()
        .py_1p5()
        .rounded(px(5.))
        .bg(if selected { SELECTED } else { CLEAR })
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

fn chrome_title_label(title: String) -> View {
    view()
        .flex_shrink(1.0)
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .tooltip(hint_tooltip(title.clone()).placement(Placement::Bottom))
        .child(
            label(title)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(13.5))
                .flex_shrink(1.0)
                .min_w(px(0.))
                .truncate(),
        )
}

fn chrome_host_badge(host_name: String, host_offline: bool) -> View {
    let tip = if host_offline {
        format!("{host_name} (Offline)")
    } else {
        host_name.clone()
    };
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(muted("·").text_size(px(12.)).flex_shrink_0())
        .child(status_dot(if host_offline { MUTED } else { SUCCESS }))
        .child(
            muted(host_name)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .max_w(px(128.))
                .truncate(),
        )
}

fn chrome_quick_git_sync_button(
    ui: Ui,
    checkout: Memo<Option<crate::files::sidebar::WorkbenchCheckoutTarget>>,
    git_status: Signal<Option<(String, crate::files::sidebar::WorkbenchGitStatus)>>,
    syncing_memo: Memo<bool>,
) -> impl IntoElement {
    dynamic(move || {
        let Some(target) = checkout.get() else {
            return view().into_element();
        };
        let expected_key = target.checkout_key();
        let current_git = git_status.with(|entry| {
            entry
                .as_ref()
                .filter(|(k, st)| k == &expected_key && st.is_git)
                .map(|(_, st)| st.clone())
        });
        let Some(st) = current_git else {
            return view().into_element();
        };

        let offline = target.host_offline;
        let syncing = syncing_memo.get();
        let unavailable = st.unavailable_reason();
        let sync_disabled = syncing || offline || unavailable.is_some();
        let has_diff = st.ahead > 0 || st.behind > 0;

        let sync_hint = if let Some(reason) = unavailable {
            reason.to_owned()
        } else if syncing || offline || has_diff {
            crate::terminals::worktrees::sync_git_button_hint(
                &st.branch,
                u32::try_from(st.ahead).unwrap_or(u32::MAX),
                u32::try_from(st.behind).unwrap_or(u32::MAX),
                syncing,
                offline,
            )
        } else {
            format!("Sync {} (up to date)", st.branch)
        };
        let a11y_label = sync_hint.clone();
        let target_sync = target.clone();
        let st_sync = st.clone();

        let icon_color = if !sync_disabled && has_diff {
            ACCENT
        } else {
            MUTED
        };

        let mut btn = press_target()
            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
            .min_h(px(26.0))
            .px_2()
            .rounded(px(5.0))
            .flex_row()
            .items_center()
            .justify_center()
            .gap_1()
            .flex_shrink_0()
            .bg(CLEAR)
            .border_1()
            .border_color(CLEAR)
            .hover(|s| s.bg(INSET))
            .active(|s| s.opacity(0.6))
            .focus(|s| s.border_color(ACCENT))
            .disabled_style(|s| s.opacity(0.4))
            .disabled(move || sync_disabled)
            .accessibility_label(move || Some(a11y_label.clone().into()))
            .tooltip(hint_tooltip(sync_hint).placement(Placement::Bottom))
            .on_press(move |_: &()| {
                crate::files::sidebar::sync_workbench_git(ui, target_sync.clone(), st_sync.clone());
            })
            .child(
                icon_tinted(Icon::Refresh, icon_color)
                    .w(px(12.5))
                    .h(px(12.5))
                    .flex_shrink_0(),
            );

        if syncing {
            btn = btn.child(
                text("Syncing…")
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(MUTED)
                    .flex_shrink_0(),
            );
        } else if has_diff {
            let mut counts = String::new();
            if st.ahead > 0 {
                counts.push_str(&format!("↑{}", st.ahead));
            }
            if st.behind > 0 {
                if !counts.is_empty() {
                    counts.push(' ');
                }
                counts.push_str(&format!("↓{}", st.behind));
            }
            btn = btn.child(
                text(counts)
                    .font_family(MONO_FONT)
                    .tabular_nums()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if sync_disabled { MUTED } else { TEXT })
                    .flex_shrink_0(),
            );
        }

        btn.into_element()
    })
}

pub fn chrome_bar(ui: Ui) -> impl IntoElement {
    let header = computed(move || build_header_model(ui));
    let active_host_state = computed(move || header.with(|h| (h.host_id.clone(), h.host_offline)));
    effect(move || {
        let (hid, offline) = active_host_state.get();
        if !hid.is_empty() && !offline {
            state::ensure_acp_runtimes_for_host(ui, &hid);
        }
    });
    let checkout = computed(move || crate::files::sidebar::resolve_chat_checkout_target(ui));
    let git_status = signal(None::<(String, crate::files::sidebar::WorkbenchGitStatus)>);
    let git_fetch_ticket = signal(0_u64);
    let syncing_memo = computed(move || ui.is_method_pending("git.sync"));

    effect(move || {
        let _rev = ui.files.workbench_git_revision.get();
        let _summary_rev = ui.review_state.summary_revision.get();
        let target = checkout.get();
        let ticket = git_fetch_ticket.get_untracked().wrapping_add(1);
        git_fetch_ticket.set(ticket);
        let Some(target) = target else {
            let _ = git_status.try_set(None);
            return;
        };
        crate::files::sidebar::fetch_checkout_git_status(
            ui,
            target,
            git_status,
            git_fetch_ticket,
            ticket,
        );
    });
    let latest_worktree = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        ui.chats.threads.with(|threads| {
            threads.get(&thread_id).and_then(|st| {
                st.messages.iter().rev().find_map(|msg| {
                    msg.parts.iter().rev().find_map(|part| {
                        let ChatContentPart::RichEmbed(embed) = part else {
                            return None;
                        };
                        if embed.kind != "worktree" {
                            return None;
                        }
                        worktree_target_from_embed(embed)
                    })
                })
            })
        })
    });
    let thread_swarm_chip = computed(move || {
        if ui.files.sidebar_open.get() {
            return None;
        }
        let tid = ui.chats.selected_thread.get();
        ui.snapshot.with(|s| {
            let t = s.chat_threads.iter().find(|t| t.id == tid)?;
            let o = t.active_orchestration.as_ref()?;
            if o.is_empty() || (o.active_swarm_id.is_none() && o.active_subagents == 0) {
                return None;
            }
            let title = if t.title.trim().is_empty() {
                "Swarm".to_owned()
            } else {
                t.title.clone()
            };
            Some((
                t.id.clone(),
                title,
                o.active_swarm_id.clone(),
                o.swarm_working,
                o.swarm_total,
                o.active_subagents,
                o.waiting_permission_count,
            ))
        })
    });
    view()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .overflow_hidden()
        .pl_2()
        .pr_3()
        .flex_row()
        .items_center()
        .gap_2()
        .window_drag(true)
        .child(
            view()
                .flex_shrink(1.0)
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .child(dynamic(move || {
                    let h = header.get();
                    let mut left = view()
                        .flex_shrink(1.0)
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .window_drag(false);
                    if let Some(task) = h.task_context {
                        left = left
                            .child(
                                muted(format!("#{}", task.card_number))
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ACCENT)
                                    .flex_shrink_0(),
                            )
                            .child(chrome_title_label(h.title.clone()));
                        if !task.stage_name.is_empty() {
                            left = left.child(
                                muted(format!("· {}", task.stage_name))
                                    .text_size(px(11.5))
                                    .flex_shrink_0(),
                            );
                        }
                        if let Some(tip) = task.attention_tooltip {
                            left = left.child(
                                crate::components::activity::task_attention_icon(tip, 13.5)
                                    .key("task-attention"),
                            );
                        }
                        if let Some(pr) = task.pr_number {
                            left = left.child(
                                muted(format!("· PR #{pr}"))
                                    .font_family(MONO_FONT)
                                    .tabular_nums()
                                    .text_size(px(11.5))
                                    .flex_shrink_0(),
                            );
                        }
                        if let Some(host_name) = h.host_name {
                            left = left.child(chrome_host_badge(host_name, h.host_offline));
                        }
                    } else if let Some(ext) = h.external_channel {
                        let plat = ChannelPlatform::from_str_lossy(&ext.platform);
                        let trigger = if ext.trigger_mode.eq_ignore_ascii_case("always") {
                            "Always"
                        } else {
                            "Mention only"
                        };
                        left = left
                            .child(
                                icon_tinted(channel_platform_icon(plat), ACCENT)
                                    .w(px(14.))
                                    .h(px(14.))
                                    .flex_shrink_0(),
                            )
                            .child(chrome_title_label(h.title.clone()));
                        if let Some(host_name) = h.host_name {
                            left = left.child(chrome_host_badge(host_name, h.host_offline));
                        }
                        left = left.child(
                            muted(format!("· {trigger}"))
                                .text_size(px(11.5))
                                .flex_shrink_0(),
                        );
                        if let Some(bot_lbl) = h.bound_bot_label {
                            left = left.child(
                                muted(format!("· {bot_lbl}"))
                                    .text_size(px(11.5))
                                    .flex_shrink_0(),
                            );
                        }
                    } else {
                        left = left.child(chrome_title_label(h.title.clone()));
                        if let Some(host_name) = h.host_name {
                            left = left.child(chrome_host_badge(host_name, h.host_offline));
                        }
                    }
                    left.into_element()
                })),
        )
        .child(view().flex_shrink_0().child(dynamic(move || {
            let Some(wt) = latest_worktree.get() else {
                return view().into_element();
            };
            let chip_label = format!("⎇ {}", wt.branch);
            view()
                .flex_row()
                .items_center()
                .flex_shrink_0()
                .window_drag(false)
                .child(compact_action(chip_label, Variant::Quiet, move |_| {
                    crate::files::sidebar::open_worktree_tab(ui, wt.clone(), WorkbenchTab::Diff);
                }))
                .into_element()
        })))
        .child(view().flex_shrink_0().child(dynamic(move || {
            let Some((tid, title, swarm_id, working, total, subagents, wait_perm)) =
                thread_swarm_chip.get()
            else {
                return view().into_element();
            };
            let dot_color = if wait_perm > 0 {
                ATTENTION
            } else if working > 0 || subagents > 0 {
                ACCENT
            } else {
                MUTED
            };
            let chip_text = if total > 0 {
                format!("Swarm {working}/{total}")
            } else if swarm_id.is_some() {
                "Swarm".to_owned()
            } else {
                format!("◉ {subagents}")
            };
            let text_color = if wait_perm > 0 { ATTENTION } else { TEXT };
            view()
                .flex_row()
                .items_center()
                .flex_shrink_0()
                .window_drag(false)
                .child(
                    press_target()
                        .h(px(24.))
                        .px_2()
                        .rounded(px(5.))
                        .bg(INSET)
                        .hover(|s| s.bg(CARD_HOVER))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip("Open Swarm"))
                        .on_press(move || {
                            if let Some(ref sid) = swarm_id {
                                super::orchestration::open_swarm_inspector(
                                    ui,
                                    tid.clone(),
                                    sid.clone(),
                                    title.clone(),
                                    super::orchestration::InspectorTab::Roster,
                                    None,
                                );
                            } else {
                                crate::files::sidebar::open_tab(ui, WorkbenchTab::Swarm);
                            }
                        })
                        .child(status_dot(dot_color))
                        .child(
                            text(chip_text)
                                .font_family(MONO_FONT)
                                .tabular_nums()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(text_color),
                        ),
                )
                .into_element()
        })))
        .child(view().flex_1().min_w(px(0.)).h_full().window_drag(true))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .window_drag(false)
                .child(chrome_quick_git_sync_button(
                    ui,
                    checkout,
                    git_status,
                    syncing_memo,
                ))
                .child(dynamic(move || {
                    let h = header.get();
                    if let Some(task) = h.task_context {
                        let cid = task.card_id;
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(compact_action("Task ↗", Variant::Quiet, move |_| {
                                crate::files::sidebar::open_task(ui, cid.clone());
                            }))
                            .into_element();
                    }
                    if h.is_conversation {
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(conversation_menu_button(ui, h.thread_id, h.conv_title))
                            .into_element();
                    }
                    if !h.has_bot {
                        return view().into_element();
                    }
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(chrome_button(Icon::Settings, "Bot Settings", move |_| {
                            if h.drawer_open {
                                ui.chats.drawer_open.set(false);
                            } else {
                                state::open_drawer(ui, DrawerTab::General);
                            }
                        }))
                        .into_element()
                })),
        )
}

pub fn screen(ui: Ui) -> impl IntoElement {
    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_row()
                .child(
                    view()
                        .flex_1()
                        .min_h(px(0.))
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_col()
                        .bg(BACKGROUND)
                        .child(needs_you_strip(ui))
                        .child(message_feed(ui))
                        .child(composer(ui)),
                )
                .child(when(
                    move || ui.chats.drawer_open.get(),
                    move || super::bot_drawer::bot_drawer(ui),
                )),
        )
        .child(when(
            move || ui.chats.rename_conv_open.get(),
            move || rename_conversation_modal(ui),
        ))
}

#[derive(Clone, PartialEq)]
struct NeedsYouStripModel {
    open_actions: Vec<PendingAction>,
    resolved_actions: Vec<PendingAction>,
}

fn needs_you_strip(ui: Ui) -> impl IntoElement {
    let seen_open_ids: Stored<BTreeSet<String>> = stored(BTreeSet::new());
    let strip = computed(move || {
        let _ = ui.chats.epoch.get();
        let thread_id = ui.chats.selected_thread.get();
        ui.snapshot.with(|snap| {
            let is_conversation = snap
                .chat_threads
                .iter()
                .find(|t| t.id == thread_id)
                .is_some_and(|t| t.owner.is_conversation());
            let bot = state::bot_for_thread(snap, &thread_id);
            let thread_host = bot
                .as_ref()
                .map(|b| snap.host_of(&b.id))
                .unwrap_or_else(|| snap.host_of(&thread_id));
            let is_main = !is_conversation
                && (state::is_main_thread_id(&thread_id)
                    || bot.as_ref().is_some_and(state::is_main_bot));
            let mut open_actions = Vec::new();
            let mut resolved_actions = Vec::new();
            for act in &snap.pending_actions {
                let belongs = if is_main {
                    state::pending_action_host(snap, act) == thread_host
                } else {
                    act.thread_id == thread_id
                };
                if !belongs {
                    continue;
                }
                if state::is_visible_pending_action(snap, act) {
                    seen_open_ids.with(|s| {
                        s.insert(act.id.clone());
                    });
                    open_actions.push(act.clone());
                } else if act.status != PendingActionStatus::Open
                    && seen_open_ids.with(|s| s.contains(&act.id))
                {
                    resolved_actions.push(act.clone());
                }
            }
            NeedsYouStripModel {
                open_actions,
                resolved_actions,
            }
        })
    });

    dynamic(move || {
        let m = strip.get();
        if m.open_actions.is_empty() && m.resolved_actions.is_empty() {
            return view().into_element();
        }
        let collapsed = ui.chats.needs_you_collapsed.get();
        let open_count = m.open_actions.len();

        let header =
            view()
                .w_full()
                .max_w(px(FEED_MAX_WIDTH))
                .px_5()
                .py_1p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    press_target()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .on_press(move |_: &()| {
                            ui.chats.needs_you_collapsed.update(|c| *c = !*c);
                        })
                        .child(
                            muted(if collapsed { "▸" } else { "▾" })
                                .text_size(px(11.5))
                                .flex_shrink_0(),
                        )
                        .child(status_dot(if open_count > 0 { ATTENTION } else { SUCCESS }))
                        .child(
                            label(if open_count > 0 {
                                format!("Needs You ({open_count})")
                            } else {
                                "Needs You".to_owned()
                            })
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.))
                            .text_color(if open_count > 0 { TEXT } else { MUTED }),
                        ),
                )
                .children((open_count == 0).then(|| {
                    compact_action("×", Variant::Quiet, move |_| {
                        seen_open_ids.with(|s| s.clear());
                        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
                    })
                    .accessibility_label(|| Some("Dismiss Needs You banner".into()))
                }));

        let mut bar = view()
            .w_full()
            .flex_shrink_0()
            .bg(SURFACE)
            .border_b_1()
            .border_color(BORDER)
            .items_center()
            .child(header);

        if !collapsed {
            let mut list = view().w_full().max_w(px(FEED_MAX_WIDTH)).px_5().pb_2();
            for act in m.open_actions {
                list = list.child(render_strip_open_action(ui, act));
            }
            for act in m.resolved_actions {
                list = list.child(render_resolved_action_line(
                    ui,
                    &act.title,
                    act.resource_ref,
                ));
            }
            bar = bar.child(list);
        }

        bar.into_element()
    })
}

fn render_strip_open_action(ui: Ui, act: PendingAction) -> impl IntoElement {
    let host_offline = act.host_offline;
    let action_id = act.id.clone();
    let options: Vec<ActionCardOption> = act
        .payload
        .get("options")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .filter(|v: &Vec<ActionCardOption>| !v.is_empty())
        .unwrap_or_else(|| {
            vec![
                ActionCardOption {
                    id: "approve".into(),
                    label: "Approve".into(),
                    style: Some("primary".into()),
                },
                ActionCardOption {
                    id: "reject".into(),
                    label: "Reject".into(),
                    style: Some("quiet".into()),
                },
            ]
        });

    let mut actions_row = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(res) = act.resource_ref.clone() {
        actions_row = actions_row.child(compact_action("Open", Variant::Quiet, move |_| {
            state::open_resource_ref(ui, &res);
        }));
    }
    for opt in options {
        let aid = action_id.clone();
        let aid_busy = action_id.clone();
        let opt_id = opt.id.clone();
        let opt_label = opt.label.clone();
        let variant = match opt.style.as_deref() {
            Some("primary") => Variant::Primary,
            Some("danger") => Variant::Danger,
            Some("quiet") => Variant::Quiet,
            _ => Variant::Secondary,
        };
        actions_row = actions_row.child(
            compact_action(opt.label.clone(), variant, move |_| {
                state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .disabled(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))),
        );
    }

    let is_pairing = act.kind == "channel_pairing";
    let clean_title = clean_action_card_title(&act.title);
    let display_title = match super::orchestration::pending_action_source_tag(&act) {
        Some(tag) => format!("{tag} · {clean_title}"),
        None => clean_title,
    };
    view()
        .w_full()
        .py_1p5()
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
                .min_w(px(0.))
                .flex_1()
                .overflow_hidden()
                .children(is_pairing.then(|| {
                    let plat = act
                        .payload
                        .get("platform")
                        .and_then(|v| v.as_str())
                        .map(ChannelPlatform::from_str_lossy)
                        .unwrap_or(ChannelPlatform::Telegram);
                    icon_tinted(channel_platform_icon(plat), ACCENT)
                        .w(px(13.))
                        .h(px(13.))
                        .flex_shrink_0()
                }))
                .child(
                    label(display_title)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(12.5))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                )
                .children(host_offline.then(|| {
                    view()
                        .flex_shrink_0()
                        .child(status("Offline", Tone::Neutral))
                })),
        )
        .child(actions_row)
}

fn render_resolved_action_line(
    ui: Ui,
    title: &str,
    resource_ref: Option<canban_types::ResourceRef>,
) -> impl IntoElement {
    view()
        .w_full()
        .py_1()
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
                .min_w(px(0.))
                .flex_1()
                .overflow_hidden()
                .child(
                    text("✓")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(SUCCESS)
                        .flex_shrink_0(),
                )
                .child(
                    muted(clean_action_card_title(title))
                        .text_size(px(12.))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        )
        .children(resource_ref.map(|res| {
            view()
                .flex_shrink_0()
                .child(compact_action("Open", Variant::Quiet, move |_| {
                    state::open_resource_ref(ui, &res);
                }))
        }))
}

fn message_feed(ui: Ui) -> impl IntoElement {
    let scroll_ref = element_ref();
    let follow = signal(true);
    let show_latest = signal(false);
    let last_layout_height = stored(0.0_f32);

    let last_thread = stored(String::new());
    effect(move || {
        let tid = ui.chats.selected_thread.get();
        if last_thread.replace(tid.clone()) != tid {
            follow.set(true);
            show_latest.set(false);
            last_layout_height.replace(0.0);
            scroll_ref.scroll_to_end(false);
        }
    });

    let streaming_state = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let pending_started = ui
            .chats
            .pending_turns
            .with(|m| m.get(&thread_id).map(|p| p.started_at_ms));
        let (has_streaming_msg, has_active_running_tool, fallback_started_at, streaming_phase) =
            ui.chats.threads.with(|m| {
                let msgs = m
                    .get(&thread_id)
                    .map(|st| st.messages.as_slice())
                    .unwrap_or(&[]);
                let streaming_msg = msgs
                    .iter()
                    .rev()
                    .find(|msg| msg.status == ChatMessageStatus::Streaming);
                let (waiting_permission, phase) = ui.snapshot.with(|snap| {
                    (
                        state::thread_active_acp_state(snap, &thread_id)
                            == Some(canban_types::AcpSessionState::WaitingPermission),
                        state::streaming_phase_and_start(snap, &thread_id, msgs),
                    )
                });
                let active_tool = !waiting_permission
                    && streaming_msg.is_some_and(state::is_trailing_tool_group_active);
                (
                    streaming_msg.is_some(),
                    active_tool,
                    streaming_msg.map(|msg| msg.created_at).unwrap_or(0),
                    phase,
                )
            });
        if has_streaming_msg {
            if has_active_running_tool {
                None
            } else {
                Some(
                    streaming_phase
                        .unwrap_or_else(|| ("Thinking…".to_owned(), fallback_started_at)),
                )
            }
        } else {
            pending_started.map(|started_at| {
                streaming_phase.unwrap_or_else(|| ("Thinking…".to_owned(), started_at))
            })
        }
    });
    let is_streaming = computed(move || streaming_state.with(Option::is_some));

    let feed = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let thread_state = ui
            .chats
            .threads
            .with(|m| m.get(&thread_id).cloned().unwrap_or_default());
        let profiles = ui.runtimes.get();
        let hosts = ui.hosts.get();
        let thread_host = ui.snapshot.with(|snap| {
            state::bot_for_thread(snap, &thread_id)
                .map(|b| snap.host_of(&b.id).to_owned())
                .unwrap_or_else(|| snap.host_of(&thread_id).to_owned())
        });
        let runtimes = state::acp_runtimes_for_host(ui, &thread_host);
        let has_acp_runtime = state::has_available_acp_runtime(&runtimes, &profiles);
        let installed_runtime_count = runtimes.installed_count();
        ui.snapshot.with(|snap| {
            let thread = snap.chat_threads.iter().find(|t| t.id == thread_id);
            let task_card = state::card_for_thread(snap, &thread_id);
            let is_task_thread =
                task_card.is_some() || state::card_id_for_thread(snap, &thread_id).is_some();
            let is_conversation = !is_task_thread
                && (thread.is_some_and(|t| t.owner.is_conversation())
                    || state::strip_host_prefix(&thread_id).starts_with("thread:conv-"));
            let bot = state::bot_for_thread(snap, &thread_id);
            let is_main = !is_conversation
                && !is_task_thread
                && (state::is_main_thread_id(&thread_id)
                    || bot.as_ref().is_some_and(state::is_main_bot));
            let main_name = snap
                .bots
                .iter()
                .find(|b| state::is_main_bot(b) && snap.host_of(&b.id) == thread_host)
                .map(state::bot_display_name)
                .unwrap_or_else(|| "Bot".to_owned());
            let bot_display_name = if let Some(card) = task_card {
                let title = if !card.title.trim().is_empty() {
                    card.title.trim()
                } else if let Some(t) = thread.filter(|t| !t.title.trim().is_empty()) {
                    t.title.trim()
                } else {
                    "Task"
                };
                if card.number > 0 {
                    format!("#{} {title}", card.number)
                } else {
                    title.to_owned()
                }
            } else if is_conversation {
                thread
                    .map(|t| t.title.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "New conversation".to_owned())
            } else {
                bot.as_ref()
                    .map(state::bot_display_name)
                    .unwrap_or_else(|| {
                        if is_main {
                            main_name.clone()
                        } else if let Some(t) = thread.filter(|t| !t.title.trim().is_empty()) {
                            t.title.clone()
                        } else {
                            "Chats".to_owned()
                        }
                    })
            };
            let is_multi_host = state::is_multi_host_workspace(snap, &hosts);
            let host_label = is_multi_host
                .then(|| state::resolve_host_display_name(snap, &hosts, &thread_host))
                .filter(|s| !s.trim().is_empty());
            let acp_label = if let Some(t) = thread {
                state::thread_acp_pill_label(t, bot.as_ref(), &runtimes)
            } else if let Some(b) = &bot {
                state::bot_acp_pill_label(b, &runtimes)
            } else {
                String::new()
            };
            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(card) = task_card {
                let stage_name = snap
                    .projects
                    .iter()
                    .find(|p| p.id == card.project_id)
                    .and_then(|p| p.workflow.stages.iter().find(|st| st.id == card.stage))
                    .map(|st| st.name.clone())
                    .unwrap_or_else(|| card.stage.clone());
                if !stage_name.trim().is_empty() {
                    meta_parts.push(stage_name);
                }
                if !acp_label.trim().is_empty() {
                    meta_parts.push(acp_label);
                }
                if let Some(h) = host_label {
                    meta_parts.push(h);
                }
            } else if is_conversation {
                if let Some(t) = thread {
                    let scope_label = match state::conversation_project_id(t) {
                        Some(ref pid) if state::is_global_project(pid) => {
                            state::general_display_name(snap, snap.host_of(&t.id))
                        }
                        Some(ref pid) => snap.project_display_name(pid),
                        None => state::general_display_name(snap, snap.host_of(&t.id)),
                    };
                    if !scope_label.trim().is_empty() {
                        meta_parts.push(scope_label);
                    }
                }
                if !acp_label.trim().is_empty() {
                    meta_parts.push(acp_label);
                }
                if let Some(h) = host_label {
                    meta_parts.push(h);
                }
            } else if !is_main && bot.is_some() {
                if !acp_label.trim().is_empty() {
                    meta_parts.push(acp_label);
                }
                if let Some(h) = host_label {
                    meta_parts.push(h);
                }
            }
            let empty_meta = meta_parts.join(" · ");
            let mut bot_names: BTreeMap<String, String> = snap
                .bots
                .iter()
                .map(|b| {
                    (
                        state::strip_host_prefix(&b.id).to_owned(),
                        state::bot_display_name(b),
                    )
                })
                .collect();
            for b in snap
                .bots
                .iter()
                .filter(|b| snap.host_of(&b.id) == thread_host)
            {
                bot_names.insert(
                    state::strip_host_prefix(&b.id).to_owned(),
                    state::bot_display_name(b),
                );
            }
            let pending_actions: Vec<PendingAction> = snap
                .pending_actions
                .iter()
                .filter(|a| {
                    if is_main {
                        state::pending_action_host(snap, a) == thread_host
                    } else {
                        a.thread_id == thread_id
                    }
                })
                .cloned()
                .collect();
            let bot_enabled = bot.as_ref().is_none_or(|b| b.enabled);
            let bot_id = bot.as_ref().map(|b| b.id.clone());
            let task_card_id = state::card_id_for_thread(snap, &thread_id);
            let has_projects = !snap.projects.is_empty();
            let has_schedules = !snap.bot_schedules.is_empty() || !snap.schedule_states.is_empty();
            let has_open_needs = state::needs_you_count(snap) > 0;
            FeedModel {
                thread_id,
                bot_id,
                task_card_id,
                is_main,
                is_conversation,
                bot_display_name,
                empty_meta,
                bot_enabled,
                bot_names,
                main_name,
                messages: thread_state.messages,
                pending_actions,
                loading: thread_state.loading,
                initialized: thread_state.initialized,
                error: thread_state.error,
                has_acp_runtime,
                installed_runtime_count,
                has_projects,
                has_schedules,
                has_open_needs,
            }
        })
    });

    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(
            scroll()
                .element_ref(&scroll_ref)
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .on_scroll(move |e: &ScrollEvent| {
                    let dist = e.content_size.height.0 - e.offset.y.0 - e.size.height.0;
                    let near_bottom =
                        canban_types::next_chat_follow_state(follow.get_untracked(), dist, 48.);
                    follow.set(near_bottom);
                    show_latest
                        .set(!near_bottom && e.content_size.height.0 > e.size.height.0 + 48.);
                })
                .child(
                    view()
                        .w_full()
                        .on_layout(move |bounds: &Bounds<Points>| {
                            let next_h = bounds.size.height.0;
                            let prev_h = last_layout_height.with(|h| *h);
                            if (next_h - prev_h).abs() > 0.5 {
                                last_layout_height.replace(next_h);
                                if follow.get_untracked() {
                                    scroll_ref.scroll_to_end(false);
                                }
                            }
                        })
                        .child(dynamic(move || {
                            let f = feed.get();
                            let mut container = view()
                                .w_full()
                                .max_w(px(FEED_MAX_WIDTH))
                                .px_6()
                                .pt_4()
                                .pb_6()
                                .gap_0()
                                .min_w(px(0.));

                            if !f.error.is_empty() {
                                let retry_tid = f.thread_id.clone();
                                let archive_tid = f.thread_id.clone();
                                let mut banner = view()
                                    .w_full()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .child(notice(f.error.clone(), Tone::Attention)),
                                    )
                                    .child(compact_action(
                                        "Retry",
                                        Variant::Secondary,
                                        move |_| {
                                            state::load_thread_messages(
                                                ui,
                                                retry_tid.clone(),
                                                false,
                                            );
                                        },
                                    ));
                                if f.is_conversation {
                                    banner = banner.child(compact_action(
                                        "Archive",
                                        Variant::Quiet,
                                        move |_| {
                                            state::update_conversation(
                                                ui,
                                                archive_tid.clone(),
                                                None,
                                                Some(true),
                                                None,
                                                None,
                                            );
                                        },
                                    ));
                                }
                                container = container.child(banner);
                            }

                            if f.messages.is_empty() {
                                if f.loading && !f.initialized {
                                    container = container.child(
                                        view()
                                            .py_8()
                                            .items_center()
                                            .child(muted("Loading…").text_size(px(13.))),
                                    );
                                } else if !f.has_acp_runtime {
                                    container = container.child(onboarding_checklist(ui, &f));
                                } else {
                                    container = container.child(empty_thread_state(ui, &f));
                                }
                            } else {
                                let now_ms = ui.now_ms();
                                let mut last_user_text: Option<String> = None;
                                let mut prev_rendered: Option<&ChatMessage> = None;
                                for (msg_idx, msg) in f.messages.iter().enumerate() {
                                    if matches!(
                                        msg.sender_kind,
                                        ChatSenderKind::User | ChatSenderKind::External
                                    ) {
                                        let text = state::extract_message_copy_text(msg);
                                        if !text.trim().is_empty() {
                                            last_user_text = Some(text);
                                        }
                                    }
                                    let has_subsequent_user_turn =
                                        f.messages[msg_idx + 1..].iter().any(|m| {
                                            matches!(
                                                m.sender_kind,
                                                ChatSenderKind::User | ChatSenderKind::External
                                            )
                                        });
                                    let has_visible_content = message_has_visible_content(msg);

                                    // 4-Tier Steer / Stop / Interrupted Rule:
                                    // Case 1: Superseded Interrupted with ZERO visible content -> skip ghost row.
                                    if msg.status == ChatMessageStatus::Interrupted
                                        && msg.sender_kind != ChatSenderKind::User
                                        && has_subsequent_user_turn
                                        && !has_visible_content
                                    {
                                        continue;
                                    }

                                    let (retry_prompt, can_continue, pin_actions) = if f.bot_enabled
                                    {
                                        match msg.status {
                                            ChatMessageStatus::Interrupted
                                                if msg.sender_kind != ChatSenderKind::User =>
                                            {
                                                if has_subsequent_user_turn {
                                                    // Case 2: Superseded Interrupted with partial content -> no Retry/Continue.
                                                    (None, false, false)
                                                } else if has_visible_content {
                                                    // Case 3a: Latest Interrupted with content -> Continue only.
                                                    (None, true, true)
                                                } else {
                                                    // Case 3b: Latest Interrupted without content -> Retry only.
                                                    let rp = last_user_text
                                                        .clone()
                                                        .filter(|t| !t.trim().is_empty());
                                                    let has_rp = rp.is_some();
                                                    (rp, false, has_rp)
                                                }
                                            }
                                            ChatMessageStatus::Failed => {
                                                // Case 4: Failed -> pin Retry ONLY when latest (!has_subsequent_user_turn).
                                                let rp = if msg.sender_kind == ChatSenderKind::User
                                                {
                                                    Some(state::extract_message_copy_text(msg))
                                                } else {
                                                    last_user_text.clone()
                                                }
                                                .filter(|t| !t.trim().is_empty());
                                                let pin = rp.is_some() && !has_subsequent_user_turn;
                                                (rp, false, pin)
                                            }
                                            ChatMessageStatus::Interrupted => {
                                                let rp =
                                                    Some(state::extract_message_copy_text(msg))
                                                        .filter(|t| !t.trim().is_empty());
                                                let pin = rp.is_some() && !has_subsequent_user_turn;
                                                (rp, false, pin)
                                            }
                                            _ => (None, false, false),
                                        }
                                    } else {
                                        (None, false, false)
                                    };

                                    let is_first = prev_rendered.is_none();
                                    let grouped = prev_rendered
                                        .is_some_and(|prev| is_grouped_with_prev(prev, msg));
                                    let is_new_turn = prev_rendered.is_some_and(|prev| {
                                        prev.sender_kind != ChatSenderKind::User
                                            && msg.sender_kind == ChatSenderKind::User
                                    });
                                    prev_rendered = Some(msg);
                                    container = container.child(render_message(
                                        ui,
                                        &f.thread_id,
                                        msg.clone(),
                                        f.bot_id.as_deref(),
                                        f.task_card_id.as_deref(),
                                        &f.bot_names,
                                        &f.main_name,
                                        &f.pending_actions,
                                        retry_prompt,
                                        can_continue,
                                        pin_actions,
                                        now_ms,
                                        is_first,
                                        grouped,
                                        is_new_turn,
                                    ));
                                }
                            }

                            centered_feed_wrapper(container).into_element()
                        }))
                        .child(when(
                            move || is_streaming.get(),
                            move || {
                                centered_feed_wrapper(
                                    view()
                                        .w_full()
                                        .max_w(px(FEED_MAX_WIDTH))
                                        .px_6()
                                        .pb_6()
                                        .min_w(px(0.))
                                        .child(streaming_indicator_footer(ui, streaming_state)),
                                )
                            },
                        )),
                ),
        )
        .child(when(
            move || show_latest.get(),
            move || {
                view()
                    .absolute()
                    .bottom(px(12.))
                    .left_0()
                    .right_0()
                    .items_center()
                    .pointer_events(PointerEvents::BoxNone)
                    .child(
                        press_target()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(SURFACE)
                            .border_1()
                            .border_color(BORDER)
                            .hover(|s| s.bg(INSET))
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .on_press(move |_: &()| {
                                follow.set(true);
                                show_latest.set(false);
                                scroll_ref.scroll_to_end(false);
                            })
                            .child(
                                text("↓ Latest")
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(TEXT),
                            ),
                    )
            },
        ))
}

fn centered_feed_wrapper(inner: impl IntoElement) -> impl IntoElement {
    view().w_full().items_center().child(inner)
}

fn onboarding_checklist(ui: Ui, f: &FeedModel) -> impl IntoElement {
    let acp_ok = f.has_acp_runtime;

    view().w_full().py_8().items_center().child(
        view()
            .w_full()
            .max_w(px(520.))
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb_1()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(
                        label(f.bot_display_name.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(15.)),
                    ),
            )
            .child(checklist_row(
                acp_ok,
                "Agent Runtime",
                if acp_ok {
                    format!("{} installed", f.installed_runtime_count.max(1))
                } else {
                    "None detected".to_owned()
                },
                "Agent Runtimes",
                if acp_ok {
                    Variant::Quiet
                } else {
                    Variant::Primary
                },
                move || ui.open_settings_section("agents"),
            )),
    )
}

fn checklist_row(
    done: bool,
    title: &'static str,
    state_label: String,
    action_label: &'static str,
    variant: Variant,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .w_full()
        .py_2p5()
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(status_dot(if done { SUCCESS } else { ATTENTION }))
                .child(
                    label(title)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(13.)),
                )
                .child(muted(state_label).text_size(px(12.))),
        )
        .child(compact_action(action_label, variant, move |_| on_click()))
}

fn empty_thread_state(ui: Ui, f: &FeedModel) -> impl IntoElement {
    let mut root = view().w_full().py_8().items_center().gap_2().child(
        label(f.bot_display_name.clone())
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(16.)),
    );
    if !f.empty_meta.is_empty() {
        root = root.child(muted(f.empty_meta.clone()).text_size(px(12.)));
    }

    if let Some(cid) = f.task_card_id.clone() {
        let chips = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                compact_action("Inspect diff", Variant::Secondary, move |_| {
                    state::send_text_prompt(
                        ui,
                        "Inspect the current diff and summarize changes".to_owned(),
                    );
                })
                .disabled(!f.bot_enabled),
            )
            .child(
                compact_action("Run checks", Variant::Secondary, move |_| {
                    state::send_text_prompt(ui, "Run checks and tests for this task".to_owned());
                })
                .disabled(!f.bot_enabled),
            )
            .child(compact_action("Open Task ↗", Variant::Quiet, move |_| {
                ui.focused_pane().open_card(cid.clone());
            }));
        return root.child(view().pt_1().child(chips));
    }

    if f.is_main {
        let mut chips = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap_2();
        if f.has_projects || f.has_schedules || f.has_open_needs {
            chips = chips.child(
                compact_action("Daily briefing", Variant::Secondary, move |_| {
                    state::send_text_prompt(ui, "Daily briefing".to_owned());
                })
                .disabled(!f.bot_enabled),
            );
            if f.has_schedules {
                chips = chips.child(
                    compact_action("Check schedules", Variant::Secondary, move |_| {
                        state::send_text_prompt(ui, "Check schedules".to_owned());
                    })
                    .disabled(!f.bot_enabled),
                );
            }
            if f.has_open_needs {
                chips = chips.child(
                    compact_action("Open needs", Variant::Secondary, move |_| {
                        state::send_text_prompt(ui, "Show open needs".to_owned());
                    })
                    .disabled(!f.bot_enabled),
                );
            }
        } else {
            chips = chips
                .child(
                    compact_action("Create a schedule", Variant::Secondary, move |_| {
                        state::send_text_prompt(ui, "Help me create a daily schedule".to_owned());
                    })
                    .disabled(!f.bot_enabled),
                )
                .child(
                    compact_action(
                        move || {
                            if state::is_creating_conversation(ui, GLOBAL_PROJECT_ID) {
                                "Creating…"
                            } else {
                                "+ New conversation"
                            }
                        },
                        Variant::Secondary,
                        move |_| {
                            state::create_conversation(ui, GLOBAL_PROJECT_ID.to_owned());
                        },
                    )
                    .disabled(move || state::is_creating_conversation(ui, GLOBAL_PROJECT_ID)),
                );
        }
        return root.child(view().pt_1().child(chips));
    }

    root
}

fn message_has_visible_content(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|part| match part {
        ChatContentPart::Text { text } => !text.trim().is_empty(),
        ChatContentPart::Thinking { text } => !text.trim().is_empty(),
        ChatContentPart::Plan { steps } => !steps.is_empty(),
        ChatContentPart::ToolCall { .. }
        | ChatContentPart::Subagent { .. }
        | ChatContentPart::SwarmAnchor { .. }
        | ChatContentPart::ActionCard(_)
        | ChatContentPart::Image { .. }
        | ChatContentPart::RichEmbed(_)
        | ChatContentPart::DiffSummary { .. } => true,
    })
}

pub(super) fn is_grouped_with_prev(prev: &ChatMessage, curr: &ChatMessage) -> bool {
    if prev.sender_kind != curr.sender_kind
        || prev.sender_id != curr.sender_id
        || prev.profile_id != curr.profile_id
    {
        return false;
    }
    if curr.status != ChatMessageStatus::Completed {
        return false;
    }
    if prev.created_at == 0 || curr.created_at == 0 {
        return false;
    }
    curr.created_at.saturating_sub(prev.created_at) <= GROUP_WINDOW_MS
}

pub(super) fn chat_rich_reader_pub(ui: Ui, thread_id: &str, body: &str) -> View {
    chat_rich_reader(ui, thread_id, body)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_transcript_message(
    ui: Ui,
    thread_id: &str,
    msg: ChatMessage,
    now_ms: u64,
    is_first: bool,
    grouped: bool,
    is_new_turn: bool,
) -> AnyElement {
    let empty_bots = BTreeMap::new();
    let bot_id = (msg.sender_kind == ChatSenderKind::Bot).then(|| msg.sender_id.clone());
    render_message(
        ui,
        thread_id,
        msg,
        bot_id.as_deref(),
        None,
        &empty_bots,
        "",
        &[],
        None,
        false,
        false,
        now_ms,
        is_first,
        grouped,
        is_new_turn,
    )
    .into_element()
}

fn chat_rich_reader(ui: Ui, thread_id: &str, body: &str) -> View {
    let tid = thread_id.to_owned();
    canban_ui_kit::markdown::rich_reader_with_links(
        body,
        move || {
            ui.notify("Copied");
        },
        move |href| crate::links::open_chat_link(ui, &tid, href),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_message(
    ui: Ui,
    thread_id: &str,
    msg: ChatMessage,
    thread_bot_id: Option<&str>,
    task_card_id: Option<&str>,
    bot_names: &BTreeMap<String, String>,
    main_name: &str,
    pending_actions: &[PendingAction],
    retry_prompt: Option<String>,
    can_continue: bool,
    always_show_retry: bool,
    now_ms: u64,
    is_first: bool,
    grouped: bool,
    is_new_turn: bool,
) -> impl IntoElement {
    let is_user = msg.sender_kind == ChatSenderKind::User;
    let sender_label = match msg.sender_kind {
        ChatSenderKind::User => "You".to_owned(),
        ChatSenderKind::Bot => {
            let bare = state::strip_host_prefix(&msg.sender_id);
            if let Some(name) = bot_names.get(bare) {
                name.clone()
            } else if state::is_main_bot_id(bare) {
                main_name.to_owned()
            } else {
                "Bot".to_owned()
            }
        }
        ChatSenderKind::Agent => "Task Agent".to_owned(),
        ChatSenderKind::System => "System".to_owned(),
        ChatSenderKind::External => msg
            .external_sender
            .as_ref()
            .map(|meta| meta.display_name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| msg.sender_id.clone()),
    };

    let timestamp = state::format_message_timestamp(msg.created_at, now_ms);
    let copy_text = state::extract_message_copy_text(&msg);

    let hovered = signal(false);

    let mut right_actions = view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .opacity(move || {
            if hovered.get() || always_show_retry {
                1.0_f32
            } else {
                0.0_f32
            }
        })
        .pointer_events(move || {
            if hovered.get() || always_show_retry {
                PointerEvents::Auto
            } else {
                PointerEvents::None
            }
        });
    if can_continue {
        right_actions =
            right_actions.child(compact_action("Continue", Variant::Primary, move |_| {
                state::send_text_prompt(ui, "Continue.".to_owned());
            }));
    }
    if let Some(prompt) = retry_prompt {
        right_actions =
            right_actions.child(compact_action("Retry", Variant::Secondary, move |_| {
                state::send_text_prompt(ui, prompt.clone());
            }));
    }
    if !copy_text.is_empty() {
        right_actions = right_actions.child(copy_icon_button(
            "Copy message",
            "Copy",
            24.,
            13.,
            INSET,
            Placement::Top,
            move || {
                drop(set_clipboard_text(&copy_text));
                ui.notify("Copied");
            },
        ));
    }

    let mut body_parts = view().gap_2().min_w(px(0.));
    let mut has_body_children = false;
    let mut idx = 0usize;
    while idx < msg.parts.len() {
        if state::is_tool_activity_part(&msg.parts[idx]) {
            let start = idx;
            while idx < msg.parts.len() && state::is_tool_activity_part(&msg.parts[idx]) {
                idx += 1;
            }
            let slice = &msg.parts[start..idx];
            if slice
                .iter()
                .any(|p| matches!(p, ChatContentPart::ToolCall { .. }))
            {
                let msg_is_streaming = msg.status == ChatMessageStatus::Streaming;
                let trailing_in_streaming_msg = msg_is_streaming && idx == msg.parts.len();
                let active_started_at = if msg_is_streaming { msg.created_at } else { 0 };
                body_parts = body_parts.child(render_tool_call_group(
                    ui,
                    &msg.id,
                    start,
                    slice,
                    active_started_at,
                    msg_is_streaming,
                    trailing_in_streaming_msg,
                ));
                has_body_children = true;
            } else {
                for (offset, part) in slice.iter().enumerate() {
                    if matches!(
                        part,
                        ChatContentPart::Text { text } | ChatContentPart::Thinking { text }
                            if text.trim().is_empty()
                    ) {
                        continue;
                    }
                    let part_idx = start + offset;
                    let part_key = format!("{}:{part_idx}", msg.id);
                    body_parts = body_parts.child(render_part(
                        ui,
                        thread_id,
                        &msg.id,
                        &part_key,
                        part,
                        pending_actions,
                        task_card_id,
                        &timestamp,
                    ));
                    has_body_children = true;
                }
            }
        } else if matches!(msg.parts[idx], ChatContentPart::Subagent { .. }) {
            let start = idx;
            while idx < msg.parts.len()
                && matches!(msg.parts[idx], ChatContentPart::Subagent { .. })
            {
                idx += 1;
            }
            body_parts = body_parts.child(super::orchestration::render_subagent_group(
                ui,
                thread_id,
                &msg.id,
                start,
                &msg.parts[start..idx],
                msg.status == ChatMessageStatus::Streaming,
                pending_actions,
                ui.chats.expanded_tools,
            ));
            has_body_children = true;
        } else if matches!(&msg.parts[idx], ChatContentPart::Plan { steps } if steps.is_empty()) {
            idx += 1;
        } else {
            let part_key = format!("{}:{idx}", msg.id);
            body_parts = body_parts.child(render_part(
                ui,
                thread_id,
                &msg.id,
                &part_key,
                &msg.parts[idx],
                pending_actions,
                task_card_id,
                &timestamp,
            ));
            has_body_children = true;
            idx += 1;
        }
    }

    let mut row = view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .gap_1p5()
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false));

    row = if is_first {
        row.pt_0()
    } else if grouped {
        row.pt_1p5()
    } else if is_new_turn {
        row.pt_6()
    } else {
        row.pt_3p5()
    };

    if is_collapsible_system_brief(&msg) {
        return row.child(render_collapsible_system_brief(
            ui, &msg, &timestamp, bot_names,
        ));
    }

    if msg.sender_kind == ChatSenderKind::System
        && msg.parts.len() == 1
        && let ChatContentPart::Text { text: notice } = &msg.parts[0]
    {
        return row.child(
            view()
                .w_full()
                .min_w(px(0.))
                .py_1()
                .flex_row()
                .items_center()
                .gap_3()
                .child(view().flex_1().min_w(px(12.)).h(px(1.)).bg(BORDER))
                .child(
                    muted(notice.clone())
                        .text_size(px(11.5))
                        .min_w(px(0.))
                        .max_w(Percentage(0.85))
                        .truncate(),
                )
                .child(view().flex_1().min_w(px(12.)).h(px(1.)).bg(BORDER)),
        );
    }

    if is_user {
        let is_optimistic = msg.id.starts_with("optimistic:");
        let is_offline_queued = state::is_message_offline_queued(ui, &msg.thread_id, &msg);
        let is_pending_bubble = is_optimistic || is_offline_queued;
        let mut bubble = view()
            .max_w(Percentage(0.78))
            .min_w(px(0.))
            .bg(SELECTED)
            .rounded(px(12.))
            .px_3p5()
            .py_2p5()
            .child(body_parts);
        if is_pending_bubble {
            bubble = bubble.opacity(0.75);
        }

        let inline_meta = is_pending_bubble || always_show_retry;
        let mut hover_meta = view()
            .flex_row()
            .items_center()
            .justify_end()
            .gap_1p5()
            .opacity(move || {
                if inline_meta || hovered.get() {
                    1.0_f32
                } else {
                    0.0_f32
                }
            })
            .pointer_events(move || {
                if inline_meta || hovered.get() {
                    PointerEvents::Auto
                } else {
                    PointerEvents::None
                }
            });
        if !inline_meta {
            hover_meta = hover_meta
                .absolute()
                .top(px(2.))
                .right_0()
                .bg(BACKGROUND)
                .rounded(px(6.))
                .px_1p5()
                .py_0p5()
                .z_index(10);
        }
        if is_offline_queued {
            hover_meta = hover_meta.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(status_dot(ATTENTION))
                    .child(muted("Queued").text_size(px(11.)).text_color(ATTENTION)),
            );
        } else if is_optimistic {
            hover_meta = hover_meta.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(live_dot(MUTED))
                    .child(muted("Sending…").text_size(px(11.))),
            );
        } else if !timestamp.is_empty() {
            hover_meta = hover_meta.child(muted(timestamp).tabular_nums().text_size(px(11.)));
        }
        hover_meta = hover_meta.child(right_actions);

        row.child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .justify_end()
                .child(bubble),
        )
        .child(hover_meta)
    } else {
        let is_external =
            msg.sender_kind == ChatSenderKind::External || msg.external_sender.is_some();
        let source_tag: Option<String> = if is_external {
            Some(
                msg.external_sender
                    .as_ref()
                    .map(|m| m.display_name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(sender_label),
            )
        } else {
            match msg.sender_kind {
                ChatSenderKind::System => Some("System".to_owned()),
                ChatSenderKind::Bot => {
                    let msg_bare = state::strip_host_prefix(&msg.sender_id);
                    let thread_bare = thread_bot_id.map(state::strip_host_prefix);
                    if thread_bare.is_some_and(|tb| tb != msg_bare) {
                        Some(format!("From {sender_label}"))
                    } else if thread_bare.is_none() && !grouped {
                        Some(sender_label)
                    } else {
                        None
                    }
                }
                ChatSenderKind::Agent if thread_bot_id.is_none() && !grouped => Some(sender_label),
                _ => None,
            }
        };

        let status_el: Option<AnyElement> = match msg.status {
            ChatMessageStatus::Streaming => None,
            ChatMessageStatus::Interrupted => Some(status("Stopped", Tone::Neutral).into_element()),
            ChatMessageStatus::Failed => Some(status("Failed", Tone::Danger).into_element()),
            ChatMessageStatus::Completed => None,
        };

        if source_tag.is_some() || is_external || status_el.is_some() {
            let mut left_meta = view().flex_row().items_center().gap_1p5();
            if let Some(tag) = source_tag {
                left_meta = left_meta.child(
                    muted(tag)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(11.5))
                        .text_color(if is_external { TEXT } else { MUTED }),
                );
            }
            if is_external {
                left_meta = left_meta.child(status("External", Tone::Neutral));
            }
            if let Some(el) = status_el {
                left_meta = left_meta.child(el);
            }
            row = row.child(left_meta);
        }

        let mut hover_meta = view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .opacity(move || {
                if always_show_retry || hovered.get() {
                    1.0_f32
                } else {
                    0.0_f32
                }
            })
            .pointer_events(move || {
                if always_show_retry || hovered.get() {
                    PointerEvents::Auto
                } else {
                    PointerEvents::None
                }
            });
        if !always_show_retry {
            hover_meta = hover_meta
                .absolute()
                .top(px(2.))
                .right_0()
                .bg(BACKGROUND)
                .rounded(px(6.))
                .px_1p5()
                .py_0p5()
                .z_index(10);
        }
        hover_meta = hover_meta.child(right_actions);
        if !timestamp.is_empty() {
            hover_meta = hover_meta.child(muted(timestamp).tabular_nums().text_size(px(11.)));
        }

        row.children(has_body_children.then_some(body_parts))
            .child(hover_meta)
    }
}

fn is_outcome_report_tool(name: &str) -> bool {
    state::is_outcome_report_tool(name)
}

fn is_collapsible_system_brief(msg: &ChatMessage) -> bool {
    if msg.sender_kind == ChatSenderKind::System {
        let sender = state::strip_host_prefix(msg.sender_id.trim());
        let is_brief_sender = sender.starts_with("workflow:")
            || sender.starts_with("schedule:")
            || sender.starts_with("merge_batch:");
        let is_brief_key = msg
            .client_request_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| {
                k.starts_with("wf:")
                    || k.starts_with("schedule:")
                    || k.starts_with("sched:")
                    || k.starts_with("merge_batch:")
            });
        if is_brief_sender || is_brief_key {
            return true;
        }
    }
    msg.parts.iter().any(|part| {
        matches!(
            part,
            ChatContentPart::RichEmbed(embed) if embed.kind.eq_ignore_ascii_case("task_step_start")
        )
    })
}

fn extract_workflow_step_label(client_request_key: Option<&str>) -> Option<String> {
    let key = client_request_key?.trim();
    let rest = key.strip_prefix("wf:")?;
    let mut parts = rest.split(':');
    let _run = parts.next()?;
    let _kind = parts.next()?;
    let step = parts.next()?.trim();
    if step.is_empty() {
        None
    } else {
        Some(step.to_owned())
    }
}

fn strip_markdown_prefix(line: &str) -> &str {
    let mut s = line.trim();
    loop {
        let mut next = s;
        let hashes = next.bytes().take_while(|&b| b == b'#').count();
        if hashes > 0 {
            let after = &next[hashes..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                next = after.trim_start();
            }
        }
        if let Some(after) = next.strip_prefix('>') {
            next = after.trim_start();
        }
        let next = next
            .strip_prefix("- ")
            .or_else(|| next.strip_prefix("* "))
            .or_else(|| next.strip_prefix("+ "))
            .unwrap_or(next);
        if next.len() == s.len() {
            break;
        }
        s = next.trim_start();
    }
    s
}

fn is_horizontal_rule_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3
        && (trimmed.bytes().all(|b| b == b'-')
            || trimmed.bytes().all(|b| b == b'*')
            || trimmed.bytes().all(|b| b == b'_')
            || trimmed.bytes().all(|b| b == b'='))
}

fn extract_workflow_brief_summary(raw: &str) -> String {
    let mut in_fence = false;
    let mut after_task_heading = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() || is_horizontal_rule_line(trimmed) {
            continue;
        }
        let stripped = strip_markdown_prefix(trimmed);
        let lower = stripped.to_ascii_lowercase();
        if after_task_heading {
            if !trimmed.starts_with('#') && !trimmed.starts_with('<') && !stripped.is_empty() {
                return normalize_inline_text(stripped);
            }
            after_task_heading = false;
        }
        if trimmed.starts_with('#') && matches!(lower.as_str(), "task" | "goal" | "objective") {
            after_task_heading = true;
            continue;
        }
        for prefix in ["task:", "card:", "title:"] {
            if lower.starts_with(prefix) {
                let rest = stripped[prefix.len()..].trim();
                if !rest.is_empty() {
                    return normalize_inline_text(rest);
                }
            }
        }
    }

    in_fence = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence
            || trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with('<')
            || is_horizontal_rule_line(trimmed)
        {
            continue;
        }
        let stripped = strip_markdown_prefix(trimmed);
        if stripped.is_empty() {
            continue;
        }
        let lower = stripped.to_ascii_lowercase();
        let is_instruction = [
            "you are ",
            "follow ",
            "do not ",
            "always ",
            "never ",
            "important:",
            "note:",
            "instructions:",
            "rules:",
            "system:",
        ]
        .iter()
        .any(|p| lower.starts_with(p));
        if !is_instruction {
            return normalize_inline_text(stripped);
        }
    }

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") || is_horizontal_rule_line(trimmed) {
            continue;
        }
        let stripped = strip_markdown_prefix(trimmed);
        if !stripped.is_empty() {
            return normalize_inline_text(stripped);
        }
    }

    "Workflow prompt".to_owned()
}

fn resolve_brief_actor(
    ui: Ui,
    embed_start: Option<&canban_types::RichEmbed>,
    bot_names: &BTreeMap<String, String>,
) -> Option<String> {
    let embed = embed_start?;
    if let Some(bot_ref) = embed.payload["bot_id"]
        .as_str()
        .or_else(|| embed.payload["bot"].as_str())
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
    {
        let bare = state::strip_host_prefix(bot_ref);
        if let Some(name) = bot_names.get(bare) {
            return Some(name.clone());
        }
        if let Some(name) = ui.snapshot.with_untracked(|s| {
            s.bots
                .iter()
                .find(|b| {
                    b.id == bot_ref
                        || state::strip_host_prefix(&b.id) == bare
                        || b.slug.trim() == bare
                })
                .map(state::bot_display_name)
        }) {
            return Some(name);
        }
    }
    embed.payload["runtime"]
        .as_str()
        .or_else(|| embed.payload["runtime_id"].as_str())
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
        .map(|s| {
            canban_runtimes::display_name(s)
                .map(str::to_owned)
                .unwrap_or_else(|| s.to_owned())
        })
}

fn render_collapsible_system_brief(
    ui: Ui,
    msg: &ChatMessage,
    timestamp: &str,
    bot_names: &BTreeMap<String, String>,
) -> View {
    let embed_start = msg.parts.iter().find_map(|part| match part {
        ChatContentPart::RichEmbed(embed) if embed.kind.eq_ignore_ascii_case("task_step_start") => {
            Some(embed)
        }
        _ => None,
    });
    let raw_prompt = {
        let text_parts: Vec<&str> = msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } if !text.trim().is_empty() => Some(text.trim()),
                _ => None,
            })
            .collect();
        if !text_parts.is_empty() {
            text_parts.join("\n\n")
        } else if let Some(embed) = embed_start {
            embed.payload["prompt"]
                .as_str()
                .or_else(|| embed.payload["body"].as_str())
                .or(embed.subtitle.as_deref())
                .unwrap_or(embed.title.as_str())
                .trim()
                .to_owned()
        } else {
            String::new()
        }
    };

    let sender_bare = state::strip_host_prefix(msg.sender_id.trim());
    let req_key = msg
        .client_request_key
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let is_worker_brief = req_key.starts_with("wf:worker:brief");
    let is_schedule = sender_bare.starts_with("schedule:")
        || req_key.starts_with("schedule:")
        || req_key.starts_with("sched:");
    let is_merge_batch =
        sender_bare.starts_with("merge_batch:") || req_key.starts_with("merge_batch:");

    let step_name = if is_worker_brief {
        None
    } else {
        extract_workflow_step_label(msg.client_request_key.as_deref()).or_else(|| {
            embed_start.and_then(|e| {
                e.payload["step"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        })
    };
    let agent_handle = resolve_brief_actor(ui, embed_start, bot_names);

    let mut meta_parts: Vec<String> = Vec::new();
    if is_worker_brief {
        meta_parts.push("Brief".to_owned());
    } else if is_schedule {
        let sched_label = sender_bare
            .strip_prefix("schedule:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.rsplit(':').next().unwrap_or(s));
        match sched_label {
            Some(name) if !name.is_empty() => meta_parts.push(format!("Schedule · {name}")),
            _ => meta_parts.push("Schedule".to_owned()),
        }
    } else if is_merge_batch {
        let batch_label = sender_bare
            .strip_prefix("merge_batch:")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match batch_label {
            Some(name) => meta_parts.push(format!("Merge Batch · {name}")),
            None => meta_parts.push("Merge Batch".to_owned()),
        }
    } else {
        match step_name {
            Some(step) => meta_parts.push(format!("Step · {step}")),
            None => meta_parts.push("Workflow Step".to_owned()),
        }
    }
    if let Some(agent) = agent_handle {
        meta_parts.push(agent);
    }
    if !timestamp.is_empty() {
        meta_parts.push(timestamp.to_owned());
    }
    let header_meta = meta_parts.join(" · ");
    let summary_line = extract_workflow_brief_summary(&raw_prompt);

    render_task_brief_block(
        ui,
        format!("wf-prompt:{}", msg.id),
        header_meta,
        summary_line,
        raw_prompt,
    )
}

fn render_task_brief_block(
    ui: Ui,
    expand_key: String,
    header_meta: String,
    summary_line: String,
    raw_prompt: String,
) -> View {
    let toggle_key = expand_key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&expand_key)));
    let has_body = !raw_prompt.trim().is_empty();

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            muted(header_meta)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .truncate(),
        );

    if has_body {
        header_row = header_row.child(
            press_target()
                .px_1p5()
                .py_0p5()
                .rounded(px(4.))
                .hover(|s| s.bg(INSET))
                .flex_shrink_0()
                .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()))
                .child(
                    muted(move || {
                        if expanded.get() {
                            "Prompt ▾"
                        } else {
                            "Prompt ▸"
                        }
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM),
                ),
        );
    }

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2p5()
        .py_1p5()
        .border_l(px(2.))
        .border_color(ACCENT)
        .gap_1()
        .child(header_row)
        .child(
            label(summary_line)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .truncate(),
        );

    if has_body {
        let prompt_body = raw_prompt;
        block = block.child(when(
            move || expanded.get(),
            move || {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .mt_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .child(
                        label(prompt_body.clone())
                            .text_size(px(12.))
                            .text_color(TEXT)
                            .select_text(),
                    )
            },
        ));
    }

    block
}

struct OutcomeReportData {
    outcome: String,
    summary: String,
    stage_or_step: Option<String>,
    commit_or_diff: Option<String>,
    card_id: Option<String>,
}

fn parse_json_value_or_string(val: &serde_json::Value) -> Option<serde_json::Value> {
    match val {
        serde_json::Value::Object(_) => Some(val.clone()),
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s.trim()).ok(),
        _ => None,
    }
}

fn json_str_field<'a>(obj: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn outcome_data_from_tool_call(
    arguments: &serde_json::Value,
    status: &str,
    output: Option<&serde_json::Value>,
    error: Option<&str>,
    fallback_card_id: Option<&str>,
) -> OutcomeReportData {
    let args_obj = parse_json_value_or_string(arguments).unwrap_or(serde_json::Value::Null);
    let out_obj = output
        .and_then(parse_json_value_or_string)
        .unwrap_or(serde_json::Value::Null);

    let outcome = json_str_field(&args_obj, &["outcome", "state", "status"])
        .or_else(|| json_str_field(&out_obj, &["outcome", "state", "status"]))
        .or_else(|| {
            let trimmed = status.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or("completed")
        .to_owned();

    let summary = json_str_field(&args_obj, &["summary", "message", "body", "reason"])
        .or_else(|| json_str_field(&out_obj, &["summary", "message", "body", "reason"]))
        .or_else(|| {
            output
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with('{'))
        })
        .or_else(|| error.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_owned();

    let stage_or_step = json_str_field(&args_obj, &["stage", "step"])
        .or_else(|| json_str_field(&out_obj, &["stage", "step"]))
        .map(str::to_owned);

    let commit_or_diff = json_str_field(&args_obj, &["commit", "diff_summary", "branch"])
        .or_else(|| json_str_field(&out_obj, &["commit", "diff_summary", "branch"]))
        .map(str::to_owned);

    let card_id = json_str_field(&args_obj, &["card_id"])
        .or_else(|| json_str_field(&out_obj, &["card_id"]))
        .or(fallback_card_id)
        .map(str::to_owned);

    OutcomeReportData {
        outcome,
        summary,
        stage_or_step,
        commit_or_diff,
        card_id,
    }
}

fn outcome_data_from_embed(embed: &RichEmbed, fallback_card_id: Option<&str>) -> OutcomeReportData {
    let outcome = json_str_field(&embed.payload, &["outcome", "state", "status"])
        .or_else(|| {
            embed
                .status
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("completed")
        .to_owned();

    let summary = json_str_field(&embed.payload, &["summary", "message", "body", "reason"])
        .or_else(|| {
            embed
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            let trimmed = embed.title.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or("")
        .to_owned();

    let stage_or_step = json_str_field(&embed.payload, &["stage", "step"]).map(str::to_owned);
    let commit_or_diff =
        json_str_field(&embed.payload, &["commit", "diff_summary", "branch"]).map(str::to_owned);
    let card_id = json_str_field(&embed.payload, &["card_id"])
        .or_else(|| {
            embed
                .resource_ref
                .as_ref()
                .filter(|r| r.kind == "card")
                .map(|r| r.id.as_str())
        })
        .or(fallback_card_id)
        .map(str::to_owned);

    OutcomeReportData {
        outcome,
        summary,
        stage_or_step,
        commit_or_diff,
        card_id,
    }
}

fn outcome_visual_style(outcome: &str) -> (&'static str, String, ThemeColor) {
    match outcome.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "succeeded" | "ok" => ("✓", "Completed".to_owned(), SUCCESS),
        "blocked" | "needs_input" | "waiting" | "paused" => {
            ("!", "Blocked · Needs input".to_owned(), ATTENTION)
        }
        "failed" | "error" | "aborted" | "cancelled" | "canceled" => {
            ("×", "Failed".to_owned(), DANGER)
        }
        "backlog" | "returned" | "requeued" => ("↩", "Returned to Backlog".to_owned(), MUTED),
        other if !other.is_empty() => {
            let mut chars = other.chars();
            let title = match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Outcome".to_owned(),
            };
            ("•", title, ACCENT)
        }
        _ => ("•", "Outcome".to_owned(), ACCENT),
    }
}

fn render_outcome_report(
    ui: Ui,
    thread_id: &str,
    data: OutcomeReportData,
    timestamp: &str,
) -> View {
    let (icon_glyph, status_title, tone_color) = outcome_visual_style(&data.outcome);

    let mut header_left = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(
            text(icon_glyph)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tone_color)
                .flex_shrink_0(),
        )
        .child(
            label(status_title)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .flex_shrink_0(),
        );
    if let Some(stage) = data.stage_or_step {
        header_left = header_left.child(
            muted(format!("· {stage}"))
                .text_size(px(11.5))
                .truncate()
                .min_w(px(0.)),
        );
    }

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(header_left);
    if !timestamp.is_empty() {
        header_row = header_row.child(
            muted(timestamp.to_owned())
                .text_size(px(11.))
                .flex_shrink_0(),
        );
    }

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2p5()
        .py_2()
        .border_l(px(2.))
        .border_color(tone_color)
        .gap_1p5()
        .child(header_row);

    if !data.summary.trim().is_empty() {
        block = block.child(
            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .child(chat_rich_reader(ui, thread_id, &data.summary)),
        );
    }

    if data.commit_or_diff.is_some() || data.card_id.is_some() {
        let mut footer = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_0p5();

        if let Some(commit) = data.commit_or_diff {
            footer = footer.child(
                muted(commit)
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .flex_1()
                    .min_w(px(0.))
                    .truncate(),
            );
        } else {
            footer = footer.child(view().flex_1().min_w(px(0.)));
        }

        if let Some(cid) = data.card_id {
            let cid_open = cid;
            footer = footer.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .child(compact_action("Diff", Variant::Quiet, move |_| {
                        crate::files::sidebar::open_tab(ui, WorkbenchTab::Diff);
                    }))
                    .child(compact_action("Task ↗", Variant::Quiet, move |_| {
                        crate::files::sidebar::open_task(ui, cid_open.clone());
                    })),
            );
        }

        block = block.child(footer);
    }

    block
}

fn render_tool_call_group(
    ui: Ui,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    active_started_at: u64,
    msg_is_streaming: bool,
    trailing_in_streaming_msg: bool,
) -> AnyElement {
    let first_tool_id = parts.iter().find_map(|p| match p {
        ChatContentPart::ToolCall { id, .. } if !id.trim().is_empty() => Some(id.trim()),
        _ => None,
    });
    let group_key = match first_tool_id {
        Some(tid) => format!("{msg_id}:tool-group:{tid}"),
        None => format!("{msg_id}:tool-group:{start_idx}"),
    };
    let toggle_key = group_key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&group_key)));

    let summary =
        state::summarize_tool_call_group(parts, msg_is_streaming, trailing_in_streaming_msg);
    let is_running = summary.is_active;
    let show_failed_style = summary.last_tool_failed;
    let summary_label = summary.label;

    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .filter(|(_, p)| match p {
            ChatContentPart::ToolCall { .. } => true,
            ChatContentPart::Thinking { text } => !text.trim().is_empty(),
            _ => false,
        })
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();
    let msg_id_owned = msg_id.to_owned();

    let mut summary_btn = press_target()
        .self_start()
        .max_w(Percentage(1.0))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1p5()
        .rounded(px(5.))
        .hover(|s| s.bg(INSET))
        .tooltip(hint_tooltip(summary_label.clone()).placement(Placement::Top))
        .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()));

    summary_btn = if is_running {
        summary_btn.child(live_dot(ACCENT).flex_shrink_0())
    } else if show_failed_style {
        summary_btn.child(
            text("×")
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(DANGER)
                .flex_shrink_0(),
        )
    } else {
        summary_btn.child(
            text("✓")
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(SUCCESS)
                .flex_shrink_0(),
        )
    };

    summary_btn = summary_btn.child(
        label(summary_label)
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if is_running { TEXT } else { MUTED })
            .flex_1()
            .min_w(px(0.))
            .truncate(),
    );
    if is_running && active_started_at > 0 {
        let elapsed_text = signal(state::format_elapsed_streaming(
            active_started_at,
            ui.now_ms(),
        ));
        let elapsed_timer = set_interval(Duration::from_millis(200), move || {
            let next = state::format_elapsed_streaming(active_started_at, ui.now_ms());
            let _ = elapsed_text.try_set(next);
        });
        cleanup(move || drop(elapsed_timer));
        summary_btn = summary_btn.child(
            text(move || elapsed_text.get())
                .font_family(MONO_FONT)
                .tabular_nums()
                .text_size(px(11.))
                .text_color(MUTED)
                .opacity(0.75)
                .flex_shrink_0(),
        );
    }
    summary_btn = summary_btn.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );

    view()
        .w_full()
        .max_w(Percentage(1.0))
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1()
        .child(summary_btn)
        .child(when(
            move || expanded.get(),
            move || {
                if owned_parts.len() == 1
                    && matches!(owned_parts[0].1, ChatContentPart::ToolCall { .. })
                {
                    let (_, part) = &owned_parts[0];
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .pl_2p5()
                        .border_l(px(1.))
                        .border_color(if is_running {
                            ACCENT
                        } else if show_failed_style {
                            DANGER
                        } else {
                            BORDER
                        })
                        .child(render_single_tool_details(part, msg_is_streaming))
                        .into_element()
                } else {
                    let mut list = view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .gap_1()
                        .pt_0p5()
                        .pl_2p5()
                        .border_l(px(1.))
                        .border_color(if is_running {
                            ACCENT
                        } else if show_failed_style {
                            DANGER
                        } else {
                            BORDER
                        });
                    for (part_idx, part) in &owned_parts {
                        let key = format!("{msg_id_owned}:{part_idx}");
                        match part {
                            ChatContentPart::ToolCall { .. } => {
                                list = list.child(render_single_tool_row(
                                    ui,
                                    &key,
                                    part,
                                    msg_is_streaming,
                                ));
                            }
                            ChatContentPart::Thinking { text: thought } => {
                                let non_empty_lines: Vec<&str> = thought
                                    .lines()
                                    .map(str::trim)
                                    .filter(|l| !l.is_empty())
                                    .collect();
                                let first_line = non_empty_lines.first().copied().unwrap_or("");
                                let has_more_lines = non_empty_lines.len() > 1;
                                let truncated = first_line.chars().count() > 100;
                                let snippet = if truncated {
                                    let head: String = first_line.chars().take(100).collect();
                                    format!("{head}…")
                                } else if has_more_lines {
                                    format!("{first_line}…")
                                } else {
                                    first_line.to_owned()
                                };
                                let thought_key = format!("{key}:thought");
                                let thought_toggle = thought_key.clone();
                                let thought_open = computed(move || {
                                    ui.chats.expanded_tools.with(|s| s.contains(&thought_key))
                                });
                                let full_thought = thought.trim().to_owned();
                                list = list.child(
                                    view()
                                        .gap_1()
                                        .child(
                                            press_target()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .py_0p5()
                                                .px_1()
                                                .rounded(px(4.))
                                                .hover(|s| s.bg(INSET))
                                                .on_press(move || {
                                                    state::toggle_tool_expanded(
                                                        ui,
                                                        thought_toggle.clone(),
                                                    );
                                                })
                                                .child(
                                                    muted(move || {
                                                        if thought_open.get() {
                                                            "▾"
                                                        } else {
                                                            "▸"
                                                        }
                                                    })
                                                    .text_size(px(11.))
                                                    .flex_shrink_0(),
                                                )
                                                .child(
                                                    muted("Thought")
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    muted(snippet)
                                                        .text_size(px(11.5))
                                                        .truncate()
                                                        .min_w(px(0.))
                                                        .flex_1(),
                                                ),
                                        )
                                        .child(when(
                                            move || thought_open.get(),
                                            move || {
                                                view().pl_4().pb_1().child(
                                                    label(full_thought.clone())
                                                        .text_size(px(11.5))
                                                        .text_color(MUTED)
                                                        .select_text(),
                                                )
                                            },
                                        )),
                                );
                            }
                            _ => {}
                        }
                    }
                    list.into_element()
                }
            },
        ))
        .into_element()
}

fn format_tool_status(raw: &str) -> (&'static str, Tone) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "running" | "in_progress" | "pending" | "started" => ("Running", Tone::Info),
        "completed" | "ok" | "done" | "succeeded" => ("Completed", Tone::Success),
        "failed" | "error" => ("Failed", Tone::Danger),
        "cancelled" | "canceled" => ("Cancelled", Tone::Neutral),
        "interrupted" | "stopped" => ("Interrupted", Tone::Neutral),
        _ => ("Running", Tone::Info),
    }
}

fn extract_tool_inline_summary(arguments: &serde_json::Value) -> Option<String> {
    let obj = arguments.as_object()?;
    for target in [
        "toolsummary",
        "commandline",
        "command",
        "cmd",
        "path",
        "file_path",
        "filepath",
        "targetfile",
        "pattern",
        "query",
        "searchpath",
        "searchdirectory",
        "url",
        "detail",
    ] {
        if let Some(val) = obj
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(target))
            .and_then(|(_, v)| v.as_str())
        {
            let norm = normalize_inline_text(val);
            if !norm.is_empty() {
                if norm.chars().count() > 80 {
                    let head: String = norm.chars().take(79).collect();
                    return Some(format!("{head}…"));
                }
                return Some(norm);
            }
        }
    }
    None
}

fn render_tool_status_glyph(raw: &str) -> AnyElement {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "running" | "in_progress" | "pending" | "started" => {
            live_dot(ACCENT).flex_shrink_0().into_element()
        }
        "completed" | "ok" | "done" | "succeeded" => text("✓")
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(SUCCESS)
            .opacity(0.85)
            .flex_shrink_0()
            .into_element(),
        "failed" | "error" => text("×")
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(DANGER)
            .flex_shrink_0()
            .into_element(),
        _ => text("—")
            .text_size(px(11.5))
            .text_color(MUTED)
            .flex_shrink_0()
            .into_element(),
    }
}

fn render_tool_mono_well(content: String, color: ThemeColor) -> View {
    view()
        .w_full()
        .min_w(px(0.))
        .rounded(px(6.))
        .bg(CODE_BG)
        .overflow_hidden()
        .child(
            scroll().w_full().max_h(px(220.)).child(
                view().w_full().px_2p5().py_2().child(
                    label(content)
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(color)
                        .select_text(),
                ),
            ),
        )
}

fn render_single_tool_details(part: &ChatContentPart, msg_is_streaming: bool) -> View {
    let ChatContentPart::ToolCall {
        name,
        arguments,
        status,
        output,
        error,
        ..
    } = part
    else {
        return view();
    };
    let effective_status = state::effective_tool_call_status(status, msg_is_streaming);
    let tool_name = normalize_inline_text(name);
    let display_name = if tool_name.is_empty() {
        "tool".to_owned()
    } else {
        crate::tool_display::format_tool_display_name(&tool_name)
    };
    let inline_summary =
        extract_tool_inline_summary(arguments).filter(|s| !display_name.contains(s.as_str()));
    let args_text = state::format_json_compact(arguments);
    let out_text = output
        .as_ref()
        .map(state::format_json_compact)
        .unwrap_or_default();
    let err_text = error.clone().unwrap_or_default();
    let (status_text, tone) = format_tool_status(effective_status);
    let mut name_group = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5();
    if let Some(summary) = inline_summary {
        name_group = name_group
            .child(
                label(display_name)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .max_w(Percentage(0.55))
                    .min_w(px(0.))
                    .truncate(),
            )
            .child(
                muted(summary)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .flex_1()
                    .min_w(px(0.))
                    .truncate(),
            );
    } else {
        name_group = name_group.child(
            label(display_name)
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        );
    }
    let header = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(render_tool_status_glyph(effective_status))
        .child(name_group)
        .child(
            view()
                .flex_shrink_0()
                .child(canban_ui_kit::status(status_text, tone)),
        );
    let mut details = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1p5()
        .pt_1()
        .pl_2()
        .child(header);
    if !args_text.is_empty() {
        details = details
            .child(muted("Arguments").text_size(px(11.)))
            .child(render_tool_mono_well(args_text, TEXT));
    }
    if !out_text.is_empty() {
        details = details
            .child(muted("Output").text_size(px(11.)))
            .child(render_tool_mono_well(out_text, TEXT));
    }
    if !err_text.is_empty() {
        details = details.child(render_tool_mono_well(err_text, DANGER));
    }
    details
}

fn render_single_tool_row(
    ui: Ui,
    part_key: &str,
    part: &ChatContentPart,
    msg_is_streaming: bool,
) -> AnyElement {
    let ChatContentPart::ToolCall {
        id,
        name,
        arguments,
        status,
        output,
        error,
    } = part
    else {
        return view().into_element();
    };
    let key = if id.is_empty() {
        part_key.to_owned()
    } else {
        id.clone()
    };
    let toggle_key = key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&key)));
    let effective_status = state::effective_tool_call_status(status, msg_is_streaming);
    let args_text = state::format_json_compact(arguments);
    let out_text = output
        .as_ref()
        .map(state::format_json_compact)
        .unwrap_or_default();
    let err_text = error.clone().unwrap_or_default();
    let (status_label, _) = format_tool_status(effective_status);
    let raw_tool_name = normalize_inline_text(name);
    let tool_name = if raw_tool_name.is_empty() {
        "tool".to_owned()
    } else {
        crate::tool_display::format_tool_display_name(&raw_tool_name)
    };
    let inline_summary =
        extract_tool_inline_summary(arguments).filter(|s| !tool_name.contains(s.as_str()));
    let tooltip_text = match &inline_summary {
        Some(s) => format!("{tool_name} · {s} ({status_label})"),
        None => format!("{tool_name} ({status_label})"),
    };
    let mut header_btn = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1()
        .rounded(px(4.))
        .hover(|s| s.bg(INSET))
        .tooltip(hint_tooltip(tooltip_text).placement(Placement::Top))
        .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()))
        .child(render_tool_status_glyph(effective_status));
    if let Some(summary) = inline_summary {
        header_btn = header_btn
            .child(
                label(tool_name)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .max_w(Percentage(0.55))
                    .min_w(px(0.))
                    .truncate(),
            )
            .child(
                muted(summary)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .flex_1()
                    .min_w(px(0.))
                    .truncate(),
            );
    } else {
        header_btn = header_btn.child(
            label(tool_name)
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        );
    }
    header_btn = header_btn.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .py_0p5()
        .gap_1()
        .child(header_btn)
        .child(when(
            move || expanded.get(),
            move || {
                let mut details = view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .gap_1p5()
                    .pt_1()
                    .pl_3();
                if !args_text.is_empty() {
                    details = details
                        .child(muted("Arguments").text_size(px(11.)))
                        .child(render_tool_mono_well(args_text.clone(), TEXT));
                }
                if !out_text.is_empty() {
                    details = details
                        .child(muted("Output").text_size(px(11.)))
                        .child(render_tool_mono_well(out_text.clone(), TEXT));
                }
                if !err_text.is_empty() {
                    details = details.child(render_tool_mono_well(err_text.clone(), DANGER));
                }
                details
            },
        ))
        .into_element()
}

pub(crate) fn render_image_preview(
    ui: Ui,
    name: &str,
    mime_type: &str,
    data_base64: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> View {
    let preview = crate::image_preview::ImagePreview {
        name: name.to_owned(),
        mime_type: mime_type.to_owned(),
        data_base64: data_base64.to_owned(),
        width,
        height,
    };
    let uri = crate::image_preview::data_uri(&preview.mime_type, &preview.data_base64);
    let caption = preview.display_name();
    let dims = preview.resolved_dimensions();
    let (box_w, box_h) = crate::image_preview::fit_image_box(dims, 360.0, 240.0, 240.0, 160.0);
    let preview_for_open = preview;
    view()
        .self_start()
        .gap_1()
        .py_1()
        .child(
            press_target()
                .self_start()
                .accessibility_label(Some(SharedString::from(format!("Preview {caption}"))))
                .rounded(px(6.))
                .overflow_hidden()
                .bg(INSET)
                .cursor(Cursor::Pointer)
                .active(|s| s.opacity(0.85))
                .on_press(move |_: &()| {
                    let _ = ui.image_preview.try_set(Some(preview_for_open.clone()));
                })
                .child(
                    image(uri)
                        .w(px(box_w))
                        .h(px(box_h))
                        .object_fit(nsh_core::ResizeMode::Contain),
                ),
        )
        .child(muted(caption).text_size(px(11.)))
}

fn render_diff_summary(
    ui: Ui,
    part_key: &str,
    summary: &str,
    files_changed: u32,
    insertions: u32,
    deletions: u32,
    files: &[canban_types::DiffFileStat],
) -> AnyElement {
    use super::diff_summary::{
        INITIAL_VISIBLE_FILES, StatSegment, file_status, files_toggle_label, show_more_label,
        split_path, stat_bar_segments, title,
    };

    let files_len = files.len();
    let has_files = !files.is_empty();
    let expand_key = format!("{part_key}:diff");
    let show_all_key = format!("{part_key}:diff:all");
    let toggle_key = expand_key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&expand_key)));
    let show_all = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&show_all_key)));

    let mut stat_bar = view().flex_row().items_center().gap(px(2.)).flex_shrink_0();
    for seg in stat_bar_segments(insertions, deletions) {
        let color = match seg {
            StatSegment::Added => SUCCESS,
            StatSegment::Deleted => DANGER,
            StatSegment::Neutral => BORDER,
        };
        stat_bar = stat_bar.child(view().w(px(6.)).h(px(6.)).rounded(px(1.5)).bg(color));
    }

    let mut right_actions = view().flex_row().items_center().gap_1().flex_shrink_0();
    if has_files {
        right_actions = right_actions.child(
            press_target()
                .px_1p5()
                .py_0p5()
                .rounded(px(4.))
                .hover(|s| s.bg(CARD_HOVER))
                .flex_shrink_0()
                .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()))
                .child(
                    muted(move || files_toggle_label(files_changed, files_len, expanded.get()))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM),
                ),
        );
    }
    right_actions = right_actions.child(compact_action("Open Diff", Variant::Quiet, move |_| {
        crate::files::sidebar::open_tab(ui, WorkbenchTab::Diff);
    }));

    let header_strip = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    icon_tinted(Icon::Branch, MUTED)
                        .w(px(13.))
                        .h(px(13.))
                        .flex_shrink_0(),
                )
                .child(
                    label(title(summary, files_changed, files_len))
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(12.5))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(
                            text(format!("+{insertions}"))
                                .font_family(MONO_FONT)
                                .text_size(px(11.5))
                                .text_color(SUCCESS)
                                .tabular_nums(),
                        )
                        .child(
                            text(format!("-{deletions}"))
                                .font_family(MONO_FONT)
                                .text_size(px(11.5))
                                .text_color(DANGER)
                                .tabular_nums(),
                        ),
                )
                .child(stat_bar),
        )
        .child(right_actions);

    let files_owned = files.to_vec();
    let show_all_toggle_key = format!("{part_key}:diff:all");

    let mut container = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .bg(SURFACE)
        .rounded(px(6.))
        .child(header_strip);

    if has_files {
        container = container.child(dynamic(move || {
            if !expanded.get() {
                return view().into_element();
            }
            let showing_all = show_all.get() || files_owned.len() <= INITIAL_VISIBLE_FILES;
            let visible_count = if showing_all {
                files_owned.len()
            } else {
                INITIAL_VISIBLE_FILES
            };
            let mut ledger = view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .child(view().w_full().h(px(1.)).bg(BORDER));

            let mut list = view().w_full().min_w(px(0.)).py_1();
            for file in files_owned.iter().take(visible_count) {
                let (badge, badge_color) = file_status(file.insertions, file.deletions);
                let (dir, name) = split_path(&file.path);
                let click_path = file.path.clone();

                let mut path_row = view()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center();
                if dir.is_empty() {
                    path_row = path_row.child(
                        label(name.to_owned())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .min_w(px(0.))
                            .truncate(),
                    );
                } else {
                    path_row = path_row
                        .child(
                            muted(dir.to_owned())
                                .text_size(px(11.5))
                                .flex_shrink(1.0)
                                .min_w(px(0.))
                                .truncate(),
                        )
                        .child(
                            label(name.to_owned())
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .flex_shrink_0(),
                        );
                }

                list = list.child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_2p5()
                        .py_1()
                        .hover(|s| s.bg(CARD_HOVER))
                        .on_press(move || {
                            crate::files::sidebar::open_diff_file(ui, click_path.clone());
                        })
                        .child(
                            text(badge)
                                .font_family(MONO_FONT)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(11.))
                                .text_color(badge_color)
                                .w(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(path_row)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .flex_shrink_0()
                                .child(
                                    text(format!("+{}", file.insertions))
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .text_color(SUCCESS)
                                        .tabular_nums(),
                                )
                                .child(
                                    text(format!("-{}", file.deletions))
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .text_color(DANGER)
                                        .tabular_nums(),
                                ),
                        ),
                );
            }

            if !showing_all {
                let remaining = files_owned.len().saturating_sub(INITIAL_VISIBLE_FILES);
                let more_key = show_all_toggle_key.clone();
                list = list.child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .px_2p5()
                        .py_1()
                        .hover(|s| s.bg(CARD_HOVER))
                        .on_press(move || state::toggle_tool_expanded(ui, more_key.clone()))
                        .child(
                            muted(show_more_label(remaining))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM),
                        ),
                );
            }

            ledger = ledger.child(list);
            ledger.into_element()
        }));
    }

    container.into_element()
}

#[allow(clippy::too_many_arguments)]
fn render_part(
    ui: Ui,
    thread_id: &str,
    msg_id: &str,
    part_key: &str,
    part: &ChatContentPart,
    pending_actions: &[PendingAction],
    task_card_id: Option<&str>,
    timestamp: &str,
) -> AnyElement {
    match part {
        ChatContentPart::Text { text } => view()
            .min_w(px(0.))
            .gap_1()
            .child(chat_rich_reader(ui, thread_id, text))
            .into_element(),
        ChatContentPart::Image {
            name,
            mime_type,
            data_base64,
            width,
            height,
        } => render_image_preview(ui, name, mime_type, data_base64, *width, *height).into_element(),
        ChatContentPart::Thinking { text } => {
            if text.trim().is_empty() {
                return view().into_element();
            }
            let key = part_key.to_owned();
            let toggle_key = key.clone();
            let text_body = text.clone();
            let expanded = computed(move || ui.chats.expanded_thinking.with(|s| s.contains(&key)));
            view()
                .pl_2p5()
                .border_l(px(2.))
                .border_color(BORDER)
                .gap_1()
                .child(
                    press_target()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .on_press(move || state::toggle_thinking_expanded(ui, toggle_key.clone()))
                        .child(
                            muted(move || {
                                if expanded.get() {
                                    "▾ Thinking"
                                } else {
                                    "▸ Thinking"
                                }
                            })
                            .text_size(px(11.5)),
                        ),
                )
                .child(when(
                    move || expanded.get(),
                    move || muted(text_body.clone()).text_size(px(12.)).select_text(),
                ))
                .into_element()
        }
        ChatContentPart::Plan { steps } => {
            if steps.is_empty() {
                return view().into_element();
            }
            let mut col = view()
                .pl_2p5()
                .border_l(px(2.))
                .border_color(ACCENT)
                .gap_1()
                .child(
                    muted("Plan")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD),
                );
            for step in steps {
                let marker = match step.status.as_str() {
                    "done" | "completed" => "✓",
                    "running" | "in_progress" => "●",
                    "failed" => "×",
                    _ => "○",
                };
                col = col.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(muted(marker).text_size(px(12.)))
                        .child(label(step.label.clone()).text_size(px(12.5))),
                );
            }
            col.into_element()
        }
        ChatContentPart::ToolCall {
            name,
            arguments,
            status,
            output,
            error,
            ..
        } => {
            if is_outcome_report_tool(name) {
                let data = outcome_data_from_tool_call(
                    arguments,
                    status,
                    output.as_ref(),
                    error.as_deref(),
                    task_card_id,
                );
                render_outcome_report(ui, thread_id, data, timestamp).into_element()
            } else {
                render_single_tool_row(ui, part_key, part, false)
            }
        }
        ChatContentPart::Subagent { .. } => super::orchestration::render_single_subagent_row(
            ui,
            thread_id,
            msg_id,
            part_key,
            part,
            pending_actions,
            ui.chats.expanded_tools,
        ),
        ChatContentPart::SwarmAnchor {
            swarm_id,
            title,
            status,
            started_at,
            finished_at,
            roster,
            board_message_count,
            latest_board_preview,
            attention_count,
            plan_progress,
        } => super::orchestration::render_swarm_anchor(
            ui,
            thread_id,
            part_key,
            swarm_id,
            title,
            status,
            *started_at,
            *finished_at,
            roster,
            *board_message_count,
            latest_board_preview.as_ref(),
            *attention_count,
            *plan_progress,
            ui.chats.expanded_tools,
        ),
        ChatContentPart::DiffSummary {
            summary,
            files_changed,
            insertions,
            deletions,
            files,
        } => render_diff_summary(
            ui,
            part_key,
            summary,
            *files_changed,
            *insertions,
            *deletions,
            files,
        ),
        ChatContentPart::RichEmbed(embed) => {
            if embed.kind.eq_ignore_ascii_case("task_outcome") {
                let data = outcome_data_from_embed(embed, task_card_id);
                return render_outcome_report(ui, thread_id, data, timestamp).into_element();
            }
            if embed.kind.eq_ignore_ascii_case("task_step_start") {
                let raw_prompt = embed.payload["prompt"]
                    .as_str()
                    .or_else(|| embed.payload["body"].as_str())
                    .or(embed.subtitle.as_deref())
                    .unwrap_or(embed.title.as_str())
                    .trim()
                    .to_owned();
                let step = embed.payload["step"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let header_meta = match step {
                    Some(s) if !timestamp.is_empty() => format!("Step · {s} · {timestamp}"),
                    Some(s) => format!("Step · {s}"),
                    None if !timestamp.is_empty() => format!("Workflow Step · {timestamp}"),
                    None => "Workflow Step".to_owned(),
                };
                let summary_line = extract_workflow_brief_summary(&raw_prompt);
                return render_task_brief_block(
                    ui,
                    format!("wf-prompt:{part_key}"),
                    header_meta,
                    summary_line,
                    raw_prompt,
                )
                .into_element();
            }
            if embed.kind == "image"
                && let (Some(mime), Some(data)) = (
                    embed.payload["mime_type"].as_str(),
                    embed.payload["data_base64"].as_str(),
                )
            {
                let name = embed.payload["name"]
                    .as_str()
                    .unwrap_or(embed.title.as_str());
                return render_image_preview(ui, name, mime, data, None, None).into_element();
            }
            render_rich_embed(ui, embed).into_element()
        }
        ChatContentPart::ActionCard(card) => {
            let matched = pending_actions.iter().find(|a| a.id == card.action_id);
            render_action_card(ui, card, matched).into_element()
        }
    }
}

fn worktree_target_from_embed(embed: &RichEmbed) -> Option<crate::files::WorkbenchWorktreeTarget> {
    let project_id = embed.payload["project_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            embed
                .resource_ref
                .as_ref()
                .and_then(|r| r.scope_id.as_deref().or(Some(r.id.as_str())))
                .filter(|s| !s.is_empty())
        })?
        .to_owned();
    let worktree_path = embed.payload["worktree_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let branch = embed.payload["branch"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(embed.title.as_str())
        .to_owned();
    Some(crate::files::WorkbenchWorktreeTarget {
        project_id,
        worktree_path,
        branch,
    })
}

fn render_worktree_embed(ui: Ui, embed: &RichEmbed) -> View {
    let branch = embed.payload["branch"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(embed.title.as_str())
        .to_owned();
    let project = embed.payload["project_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(embed.subtitle.as_deref())
        .unwrap_or("")
        .to_owned();
    let files_changed = embed.payload["files_changed"].as_u64().unwrap_or(0);
    let insertions = embed.payload["insertions"].as_u64().unwrap_or(0);
    let deletions = embed.payload["deletions"].as_u64().unwrap_or(0);
    let files_label = format!(
        "{files_changed} file{}",
        if files_changed == 1 { "" } else { "s" }
    );
    let target = worktree_target_from_embed(embed);

    let mut summary = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .flex_1()
        .child(
            label(format!("⎇ {branch}"))
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(12.5))
                .truncate(),
        );
    if !project.is_empty() {
        summary = summary
            .child(muted("·").text_size(px(12.)))
            .child(muted(project).text_size(px(12.)).truncate());
    }
    summary = summary
        .child(muted("·").text_size(px(12.)))
        .child(
            text(format!("+{insertions}"))
                .text_size(px(12.))
                .text_color(SUCCESS)
                .tabular_nums(),
        )
        .child(
            text(format!("-{deletions}"))
                .text_size(px(12.))
                .text_color(DANGER)
                .tabular_nums(),
        )
        .child(muted("·").text_size(px(12.)))
        .child(muted(files_label).text_size(px(12.)).tabular_nums());

    let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(wt) = target {
        let wt_diff = wt.clone();
        let wt_files = wt.clone();
        let wt_shell = wt;
        actions = actions
            .child(compact_action("Diff", Variant::Quiet, move |_| {
                crate::files::sidebar::open_worktree_tab(ui, wt_diff.clone(), WorkbenchTab::Diff);
            }))
            .child(compact_action("Files", Variant::Quiet, move |_| {
                crate::files::sidebar::open_worktree_tab(ui, wt_files.clone(), WorkbenchTab::Files);
            }))
            .child(
                compact_action(">_", Variant::Quiet, move |_| {
                    crate::files::sidebar::open_worktree_tab(
                        ui,
                        wt_shell.clone(),
                        WorkbenchTab::Shell,
                    );
                })
                .accessibility_label(|| Some("Open terminal".into())),
            );
    }

    view()
        .w_full()
        .pl_3()
        .pr_2()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(summary)
        .child(actions)
}

fn render_pr_embed(ui: Ui, embed: &RichEmbed) -> View {
    let number = embed.payload["number"].as_u64().unwrap_or(0);
    let title = embed.payload["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(embed.title.as_str())
        .to_owned();
    let pr_status_raw = embed.payload["status"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(embed.status.as_deref())
        .unwrap_or("open");
    let pr_status_lower = pr_status_raw.trim().to_ascii_lowercase();
    let pr_status = match pr_status_lower.as_str() {
        "open" => "Open".to_owned(),
        "merged" => "Merged".to_owned(),
        "closed" => "Closed".to_owned(),
        "draft" => "Draft".to_owned(),
        _ => title_case_status(pr_status_raw),
    };
    let url = embed.payload["url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let target = worktree_target_from_embed(embed);

    let heading = if number > 0 {
        format!("PR #{number} · {title}")
    } else {
        title
    };
    let status_tone = match pr_status_lower.as_str() {
        "merged" => Tone::Success,
        "closed" => Tone::Danger,
        "draft" => Tone::Neutral,
        _ => Tone::Info,
    };

    let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(wt) = target {
        actions = actions.child(compact_action("Diff", Variant::Quiet, move |_| {
            crate::files::sidebar::open_worktree_tab(ui, wt.clone(), WorkbenchTab::Diff);
        }));
    }
    if let Some(pr_url) = url {
        actions = actions.child(compact_action("Open PR", Variant::Quiet, move |_| {
            crate::github::open_url(ui, pr_url.clone());
        }));
    }

    view()
        .w_full()
        .pl_3()
        .pr_2()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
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
                .child(
                    label(heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5))
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(status(pr_status, status_tone)),
        )
        .child(actions)
}

fn render_card_embed(ui: Ui, embed: &RichEmbed) -> View {
    let card_id = embed
        .resource_ref
        .as_ref()
        .filter(|r| r.kind == "card" && !r.id.is_empty())
        .map(|r| r.id.clone())
        .or_else(|| {
            embed.payload["card_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let fallback_number = embed.payload["number"].as_u64().filter(|&n| n > 0);
    let fallback_title = embed.title.clone();
    let fallback_stage = embed
        .status
        .clone()
        .or_else(|| {
            embed.payload["stage"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let fallback_project = embed
        .resource_ref
        .as_ref()
        .and_then(|r| r.scope_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            embed.payload["project_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            embed
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(|p| {
            if state::is_global_project(p) {
                "General".to_owned()
            } else {
                p.to_owned()
            }
        })
        .unwrap_or_default();
    let res_ref = embed.resource_ref.clone();

    let live_info = computed({
        let cid = card_id.clone();
        let fallback_title = fallback_title.clone();
        let fallback_stage = fallback_stage.clone();
        let fallback_project = fallback_project.clone();
        move || {
            if cid.is_empty() {
                return (
                    fallback_number,
                    fallback_title.clone(),
                    fallback_project.clone(),
                    fallback_stage.clone(),
                    None::<canban_types::AcpSessionState>,
                );
            }
            ui.snapshot.with(|s| {
                let card = s.cards.iter().find(|c| c.id == cid);
                let number = card
                    .and_then(|c| (c.number > 0).then_some(c.number))
                    .or(fallback_number);
                let title = card
                    .map(|c| c.title.clone())
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| fallback_title.clone());
                let project_name = if let Some(c) = card {
                    if state::is_global_project(&c.project_id) {
                        "General".to_owned()
                    } else {
                        s.projects
                            .iter()
                            .find(|p| p.id == c.project_id)
                            .map(|p| p.name.clone())
                            .filter(|n| !n.trim().is_empty())
                            .unwrap_or_else(|| fallback_project.clone())
                    }
                } else if !fallback_project.is_empty() {
                    if state::is_global_project(&fallback_project) {
                        "General".to_owned()
                    } else {
                        s.projects
                            .iter()
                            .find(|p| p.id == fallback_project)
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| fallback_project.clone())
                    }
                } else {
                    String::new()
                };
                let stage = card
                    .map(|c| {
                        s.projects
                            .iter()
                            .find(|p| p.id == c.project_id)
                            .and_then(|p| p.workflow.stages.iter().find(|st| st.id == c.stage))
                            .map(|st| st.name.clone())
                            .unwrap_or_else(|| c.stage.clone())
                    })
                    .unwrap_or_else(|| fallback_stage.clone());
                let expected_tid = canban_types::resource_thread_id("card", &cid);
                let tid = s
                    .chat_threads
                    .iter()
                    .find(|t| {
                        t.id == expected_tid
                            || (t.owner.owner_kind() == "card" && t.owner.owner_id() == cid)
                    })
                    .map(|t| t.id.as_str())
                    .unwrap_or(expected_tid.as_str());
                let acp_state = s
                    .acp_sessions
                    .iter()
                    .find(|a| a.thread_id == tid && a.state.is_active())
                    .map(|a| a.state)
                    .or_else(|| {
                        s.chat_threads
                            .iter()
                            .find(|t| t.id == tid)
                            .and_then(|t| t.active_acp_state)
                            .filter(|st| st.is_active())
                    });
                (number, title, project_name, stage, acp_state)
            })
        }
    });

    let cid_open = card_id.clone();
    view().w_full().child(
        press_target()
            .w_full()
            .pl_3()
            .pr_2p5()
            .py_2()
            .bg(INSET)
            .hover(|s| s.bg(SELECTED))
            .border_l(px(2.))
            .border_color(BORDER)
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .on_press(move |_: &()| {
                if !cid_open.is_empty() {
                    ui.focused_pane().open_card(cid_open.clone());
                } else if let Some(ref res) = res_ref {
                    state::open_resource_ref(ui, res);
                }
            })
            .child(dynamic(move || {
                let (number, title, project_name, stage, acp_state) = live_info.get();
                let mut left = view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.))
                    .flex_1()
                    .overflow_hidden();
                if let Some(num) = number {
                    left = left.child(
                        muted(format!("#{num}"))
                            .text_size(px(12.))
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }
                left = left.child(
                    label(title)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                );
                if !project_name.is_empty() {
                    left = left.child(muted(project_name).text_size(px(11.5)).flex_shrink_0());
                }
                let mut right = view().flex_row().items_center().gap_1p5().flex_shrink_0();
                if let Some(st) = acp_state {
                    let (bot_label, tone) = match st {
                        canban_types::AcpSessionState::Starting => ("Starting", Tone::Info),
                        canban_types::AcpSessionState::WaitingPermission => {
                            ("Needs approval", Tone::Attention)
                        }
                        _ => ("Running", Tone::Info),
                    };
                    right = right.child(status(bot_label, tone));
                }
                if !stage.is_empty() {
                    right = right.child(status(stage, Tone::Neutral));
                }
                right = right.child(
                    icon_tinted(Icon::Forward, MUTED)
                        .w(px(12.))
                        .h(px(12.))
                        .flex_shrink_0(),
                );
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(left)
                    .child(right)
                    .into_element()
            })),
    )
}

fn render_rich_embed(ui: Ui, embed: &RichEmbed) -> impl IntoElement {
    if embed.kind == "card"
        || embed.kind == "card_status"
        || embed
            .resource_ref
            .as_ref()
            .is_some_and(|r| r.kind == "card")
    {
        return render_card_embed(ui, embed);
    }
    if embed.kind == "worktree" {
        return render_worktree_embed(ui, embed);
    }
    if embed.kind == "pr" {
        return render_pr_embed(ui, embed);
    }
    let mut header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(
                    label(embed.title.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(13.))
                        .truncate(),
                )
                .children(
                    embed
                        .status
                        .as_ref()
                        .map(|s| status(title_case_status(s), embed_status_tone(s))),
                ),
        );
    if let Some(res) = embed.resource_ref.clone() {
        header = header.child(compact_action("Open", Variant::Quiet, move |_| {
            state::open_resource_ref(ui, &res);
        }));
    }

    let mut body = view()
        .pl_3()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(BORDER)
        .gap_1()
        .child(header);

    if let Some(sub) = &embed.subtitle
        && !sub.is_empty()
    {
        body = body.child(muted(sub.clone()).text_size(px(12.)));
    }
    for f in &embed.fields {
        body = body.child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(muted(format!("{}:", f.label)).text_size(px(12.)))
                .child(label(f.value.clone()).text_size(px(12.))),
        );
    }
    body
}

fn title_case_status(raw: &str) -> String {
    let trimmed = raw.trim().replace('_', " ");
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn embed_status_tone(raw: &str) -> Tone {
    match raw.trim().to_ascii_lowercase().as_str() {
        "failed" | "error" | "blocked" | "denied" | "rejected" | "closed" => Tone::Danger,
        "completed" | "merged" | "succeeded" | "approved" | "done" | "ok" | "passed" => {
            Tone::Success
        }
        "warning" | "attention" | "waiting" | "pending" | "interrupted" => Tone::Attention,
        "cancelled" | "canceled" | "draft" | "skipped" | "offline" => Tone::Neutral,
        _ => Tone::Info,
    }
}

pub(super) fn action_terminal_presentation(status: &str) -> (ThemeColor, &'static str, String) {
    match status.trim().to_ascii_lowercase().as_str() {
        "approved" | "completed" | "allowed" | "accepted" => (SUCCESS, "✓", "Approved".to_owned()),
        "rejected" | "denied" | "declined" | "cancelled" | "canceled" => {
            (DANGER, "×", "Denied".to_owned())
        }
        "superseded" => (MUTED, "—", "Superseded".to_owned()),
        "expired" => (MUTED, "—", "Expired".to_owned()),
        other => (MUTED, "—", title_case_status(other)),
    }
}

pub(super) fn clean_action_card_title(raw: &str) -> String {
    crate::tool_display::clean_action_card_title(raw)
}

pub(super) fn render_approval_fields_rows(fields: &[(String, String)]) -> View {
    let mut rows = view().w_full().min_w(px(0.)).gap_1();
    for (field_label, field_value) in fields {
        let mut val_el = label(field_value.clone())
            .text_size(px(12.))
            .text_color(TEXT)
            .truncate()
            .min_w(px(0.))
            .flex_1()
            .select_text();
        if crate::tool_display::field_uses_mono(field_label) {
            val_el = val_el.font_family(MONO_FONT).text_size(px(11.5));
        }
        rows = rows.child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    muted(field_label.clone())
                        .text_size(px(11.5))
                        .w(px(64.))
                        .flex_shrink_0(),
                )
                .child(val_el),
        );
    }
    rows
}

pub(super) fn extract_action_card_preview(
    body: &str,
    payload: &serde_json::Value,
) -> Option<String> {
    if !body.trim().is_empty() {
        return None;
    }
    let pick_str = |obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]| {
        keys.iter().find_map(|k| {
            obj.get(*k)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    };
    if let Some(tc) = payload
        .get("tool_call")
        .and_then(serde_json::Value::as_object)
    {
        for nested_key in ["rawInput", "input", "arguments"] {
            if let Some(nested) = tc.get(nested_key).and_then(serde_json::Value::as_object)
                && let Some(found) =
                    pick_str(nested, &["command", "cmd", "path", "file_path", "filePath"])
            {
                return Some(found);
            }
        }
        if let Some(found) = pick_str(tc, &["command", "cmd", "path", "file_path", "filePath"]) {
            return Some(found);
        }
        for nested_key in ["rawInput", "input", "arguments"] {
            if let Some(nested) = tc.get(nested_key) {
                let compact = state::format_json_compact(nested);
                if !compact.is_empty() && compact != "{}" {
                    return Some(compact);
                }
            }
        }
        if let Some(found) = pick_str(tc, &["title", "name"]) {
            return Some(found);
        }
    }
    if let Some(obj) = payload.as_object()
        && let Some(found) = pick_str(
            obj,
            &[
                "command",
                "cmd",
                "path",
                "file_path",
                "filePath",
                "body",
                "summary",
            ],
        )
    {
        return Some(found);
    }
    None
}

pub(super) fn action_option_variant(opt: &ActionCardOption) -> Variant {
    match opt
        .style
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("primary" | "allow_once" | "allow_always") => Variant::Primary,
        Some("danger" | "reject_once" | "reject_always") => Variant::Danger,
        Some("quiet") => Variant::Quiet,
        Some("secondary") => Variant::Secondary,
        _ => match opt.id.trim().to_ascii_lowercase().as_str() {
            "allow_once" | "approve" => Variant::Primary,
            "reject_once" | "reject_always" | "deny" => Variant::Danger,
            "reject" | "cancel" => Variant::Quiet,
            _ => Variant::Secondary,
        },
    }
}

fn render_action_card(ui: Ui, card: &ActionCard, live: Option<&PendingAction>) -> impl IntoElement {
    let host_offline = live.is_some_and(|a| a.host_offline);
    let effective_status = live.map(|a| a.status.as_str()).unwrap_or_else(|| {
        if card.status.is_empty() {
            "open"
        } else {
            card.status.as_str()
        }
    });
    let display_title = clean_action_card_title(&card.title);
    let preview_payload = live.map(|a| &a.payload).unwrap_or(&card.payload);
    let is_open = effective_status == "open";
    if !is_open {
        let (rail_color, glyph, status_label) = action_terminal_presentation(effective_status);
        let target_hint = crate::tool_display::extract_approval_target_hint(preview_payload)
            .filter(|h| !display_title.contains(h.as_str()));
        let collapsed_label = match target_hint {
            Some(hint) => format!("{display_title} · {hint}"),
            None => display_title,
        };
        return view()
            .w_full()
            .pl_2p5()
            .py_1()
            .border_l(px(2.))
            .border_color(rail_color)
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
                    .child(
                        text(glyph)
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rail_color)
                            .flex_shrink_0(),
                    )
                    .child(
                        muted(collapsed_label)
                            .text_size(px(12.))
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .child(muted(status_label).text_size(px(11.)).flex_shrink_0()),
            )
            .children(card.resource_ref.clone().map(|res| {
                compact_action("Open", Variant::Quiet, move |_| {
                    state::open_resource_ref(ui, &res);
                })
            }));
    }
    // Keep Card review/merge gates calm in Chats: status + entry only, opening the Card page.
    let card_only_entry = card.resource_ref.as_ref().is_some_and(|r| r.kind == "card")
        && !matches!(
            card.kind.as_str(),
            "permission" | "mcp_approval" | "card_proposal"
        );
    if card_only_entry {
        let res_open = card.resource_ref.clone();
        return view()
            .w_full()
            .pl_3()
            .pr_2p5()
            .py_2()
            .bg(INSET)
            .border_l(px(2.))
            .border_color(if host_offline { MUTED } else { ATTENTION })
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
                    .child(
                        label(display_title)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.5))
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .child(if host_offline {
                        status("Offline", Tone::Neutral)
                    } else {
                        status("Open", Tone::Attention)
                    }),
            )
            .children(res_open.map(|res| {
                compact_action("Task ↗", Variant::Quiet, move |_| {
                    state::open_resource_ref(ui, &res);
                })
            }));
    }

    let action_id = card.action_id.clone();
    let open_badge_label = if matches!(card.kind.as_str(), "permission" | "mcp_approval") {
        "Approval"
    } else {
        "Open"
    };

    let mut header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(
                    label(display_title)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(13.))
                        .truncate(),
                )
                .child(if host_offline {
                    status("Offline", Tone::Neutral)
                } else {
                    status(open_badge_label, Tone::Attention)
                }),
        );
    if let Some(res) = card.resource_ref.clone() {
        header = header.child(compact_action("Open", Variant::Quiet, move |_| {
            state::open_resource_ref(ui, &res);
        }));
    }

    let mut box_view = view()
        .pl_3()
        .pr_3()
        .py_2p5()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(if host_offline { MUTED } else { ATTENTION })
        .gap_2()
        .child(header);

    let approval_fields = crate::tool_display::extract_approval_fields(preview_payload);
    if !approval_fields.is_empty() {
        box_view = box_view.child(render_approval_fields_rows(&approval_fields));
    } else if !card.body.trim().is_empty()
        && !crate::tool_display::is_internal_policy_reason(&card.body)
    {
        box_view = box_view.child(read_text(card.body.clone()));
    } else if let Some(preview) = extract_action_card_preview("", preview_payload) {
        box_view = box_view.child(
            label(preview)
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .text_color(TEXT)
                .select_text(),
        );
    }

    if is_open {
        let mut btn_row = view().flex_row().flex_wrap().items_center().gap_1p5();
        let options = if card.options.is_empty() {
            vec![
                ActionCardOption {
                    id: "approve".into(),
                    label: "Approve".into(),
                    style: Some("primary".into()),
                },
                ActionCardOption {
                    id: "reject".into(),
                    label: "Reject".into(),
                    style: Some("quiet".into()),
                },
            ]
        } else {
            card.options.clone()
        };
        for opt in options {
            let aid = action_id.clone();
            let aid_busy = action_id.clone();
            let opt_id = opt.id.clone();
            let opt_label = opt.label.clone();
            let variant = action_option_variant(&opt);
            btn_row = btn_row.child(
                compact_action(opt.label.clone(), variant, move |_| {
                    state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
                })
                .disabled(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))),
            );
        }
        box_view = box_view.child(btn_row);
    }

    box_view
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

fn composer(ui: Ui) -> impl IntoElement {
    let editor = MarkdownInput::new();
    let covered = computed(move || {
        ui.quick_open.get() || !ui.utility_popup.get().is_empty() || ui.chats.rename_conv_open.get()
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
            && !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
            && !ui.chats.rename_conv_open.get()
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

    // Up/Down arrows navigate composer input history at the top/bottom line boundary
    // (preserving queued-head pull on empty composer and normal multi-line caret movement).
    effect(move || {
        let _ = editor.focus_epoch.get();
        if !editor.active.get() || editor.held.get() || !shortcut_allowed() {
            return;
        }
        let bind_arrows = move || {
            on_key_with(
                "up",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    over_focused: nsh_core::keymap::OverFocused::Always,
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
                    over_focused: nsh_core::keymap::OverFocused::Always,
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
        ui.chats.session_usage.with(|m| m.get(&tid).cloned())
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
            .placeholder(move || Some(SharedString::from(composer_placeholder.get()))),
        ui.chats.draft,
        scope_project,
        crate::references::ReferenceFormat::Markdown,
        None,
        Some(ui.chats.bot_commands),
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
        let (ev_seq, _ev_bot_id) = ui.chats.bot_commands_event.get();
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
            ui.native_modal.set(true);
            next_frame().await;
            let result = file_dialog()
                .title("Attach images")
                .button_label("Attach")
                .open_files()
                .await;
            ui.native_modal.set(false);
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
        let stopping = ui.chats.stopping_threads.with(|s| s.contains(&thread_id));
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
                                        .rounded(px(6.))
                                        .bg(INSET)
                                        .max_w(px(220.))
                                        .child(
                                            image(thumb_uri)
                                                .w(px(20.))
                                                .h(px(20.))
                                                .rounded(px(4.))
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
                                                .rounded(px(4.))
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
                                                    .rounded(px(6.))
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
                                            crate::components::composer::desktop_queue_button(
                                                || false,
                                                move |_| {
                                                    state::enqueue_current(ui);
                                                },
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
        .rounded(px(5.))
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
    canonical_acp_effort_value, channel_platform_icon, default_effort_for_acp_model,
    default_orchestrator_role_model, effort_matches_level, extract_collapsed_model_effort,
    format_effort_label, is_effort_supported, normalize_selected_model_id,
    supported_efforts_for_acp_model, supported_efforts_for_orchestrator_role,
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
                    .rounded(px(6.))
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
                                .rounded(px(5.))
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

/// Native Settings-style Orchestrator role row (Planner or Worker) with flat native
/// `popup_menu` selectors for Model and Effort (no nested scrollbars or nested borders).
#[allow(clippy::too_many_arguments)]
fn acp_orchestrator_role_row(
    ui: Ui,
    rt: AcpRuntimeEntry,
    is_planner: bool,
    row_label: &'static str,
    candidates: Vec<AcpChoiceOption>,
    explicit_model: Option<String>,
    inherited_model: Option<String>,
    explicit_effort: Option<String>,
    inherited_effort: Option<String>,
    sub_menu_open: Option<Signal<bool>>,
    on_select_model: impl Fn(Option<String>) + Clone + 'static,
    on_select_effort: impl Fn(Option<String>) + Clone + 'static,
) -> AnyElement {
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
            true,
            "Planner",
            planner_candidates.clone(),
            exp.planner_model,
            inh.planner_model,
            exp.planner_effort,
            inh.planner_effort,
            sub_menu_open,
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
            false,
            "Worker",
            worker_candidates.clone(),
            exp.worker_model,
            inh.worker_model,
            exp.worker_effort,
            inh.worker_effort,
            sub_menu_open,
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

fn rename_conversation_modal(ui: Ui) -> impl IntoElement {
    let close = move || state::close_rename_conversation(ui);
    on_key_with(
        "escape",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| state::close_rename_conversation(ui),
    );
    let save = move || {
        let tid = ui.chats.rename_conv_thread_id.get_untracked();
        let title = ui.chats.rename_conv_title.get_untracked();
        if !tid.is_empty() && !title.trim().is_empty() {
            state::update_conversation(ui, tid, Some(title), None, None, None);
        }
    };

    nsh_base::dialog()
        .animation(canban_ui_kit::motion::modal)
        .close_on_escape(true)
        .close_on_backdrop_press(true)
        .on_cancel(close)
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .p_5()
                .bg(rgba(0x00000055))
                .items_center()
                .justify_center()
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .on_press(close)
                        .label("Dismiss rename conversation dialog"),
                )
                .child(
                    view()
                        .relative()
                        .w(px(380.))
                        .max_w(Percentage(0.92))
                        .bg(SURFACE)
                        .border_1()
                        .border_color(BORDER)
                        .rounded(px(10.))
                        .overflow_hidden()
                        .flex_col()
                        .child(
                            view()
                                .h(px(42.))
                                .px_4()
                                .flex_shrink_0()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    label("Rename conversation")
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(13.5)),
                                )
                                .child(chrome_button(Icon::Close, "Close", move |_| {
                                    state::close_rename_conversation(ui);
                                })),
                        )
                        .child(view().p_4().gap_2().child(bound_field(
                            move || ui.chats.rename_conv_title.get(),
                            move |v| ui.chats.rename_conv_title.set(v.to_owned()),
                            "Conversation title",
                        )))
                        .child(
                            view()
                                .px_4()
                                .py_3()
                                .flex_shrink_0()
                                .border_t_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_end()
                                .gap_2()
                                .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                    state::close_rename_conversation(ui);
                                }))
                                .child(
                                    compact_action("Save", Variant::Primary, move |_| save())
                                        .disabled(move || {
                                            ui.chats.rename_conv_title.with(|t| t.trim().is_empty())
                                        }),
                                ),
                        ),
                ),
        )
}
