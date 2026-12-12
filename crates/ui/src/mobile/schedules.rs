//! Mobile Schedules page (pushed from Settings): configured schedules and recent scheduled runs.
use super::{
    CardSegment, MobileState,
    chrome::{
        empty_state, hairline_divider, hairline_list_inset, is_android, is_ios, mobile_footnote,
        mobile_inline_button, mobile_switch, mobile_title, offline_sync_banner, section_header,
        trigger_haptic,
    },
};
use crate::presenter::*;
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, element::header::HeaderItem, prelude::*};
use serde_json::json;

#[derive(Clone, PartialEq)]
struct ScheduleRowModel {
    id: String,
    project_name: String,
    workflow_name: String,
    rule_id: String,
    cron: String,
    enabled: bool,
    last_scheduled_at: Option<u64>,
}

#[derive(Clone, PartialEq)]
struct BotScheduleRowModel {
    id: String,
    thread_id: String,
    bot_name: String,
    name: String,
    cron: String,
    enabled: bool,
}

#[derive(Clone, PartialEq)]
struct ScheduledRunRowModel {
    id: String,
    workflow_name: String,
    rule_id: String,
    state: String,
    card_id: Option<String>,
    created_at: u64,
}

#[derive(Clone, PartialEq)]
struct SchedulesModel {
    schedules: Vec<ScheduleRowModel>,
    bot_schedules: Vec<BotScheduleRowModel>,
    recent_runs: Vec<ScheduledRunRowModel>,
}

fn build_schedules_model(ui: Ui) -> SchedulesModel {
    ui.snapshot.with(|s| {
        let project_name = |pid: &str| -> String {
            s.projects
                .iter()
                .find(|p| p.id == pid)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "Global".to_owned())
        };

        let mut schedules: Vec<ScheduleRowModel> = s
            .schedule_states
            .iter()
            .map(|st| ScheduleRowModel {
                id: st.id.clone(),
                project_name: project_name(&st.project_id),
                workflow_name: st.workflow_name.clone(),
                rule_id: st.rule_id.clone(),
                cron: st.cron.clone(),
                enabled: st.enabled,
                last_scheduled_at: st.last_scheduled_at,
            })
            .collect();
        schedules.sort_by(|a, b| {
            b.enabled
                .cmp(&a.enabled)
                .then_with(|| a.workflow_name.cmp(&b.workflow_name))
                .then_with(|| a.rule_id.cmp(&b.rule_id))
        });

        let mut bot_schedules: Vec<BotScheduleRowModel> = s
            .bot_schedules
            .iter()
            .map(|sc| {
                let bare = crate::chats::state::strip_host_prefix(&sc.bot_id);
                let bot = s.bots.iter().find(|b| b.id == sc.bot_id).or_else(|| {
                    s.bots
                        .iter()
                        .find(|b| crate::chats::state::strip_host_prefix(&b.id) == bare)
                });
                let bot_name = bot
                    .map(crate::chats::state::bot_display_name)
                    .unwrap_or_else(|| bare.to_owned());
                let thread_id = s
                    .chat_threads
                    .iter()
                    .find(|t| t.bot_id.as_deref() == Some(sc.bot_id.as_str()))
                    .or_else(|| {
                        bot.and_then(|b| {
                            s.chat_threads
                                .iter()
                                .find(|t| t.bot_id.as_deref() == Some(b.id.as_str()))
                        })
                    })
                    .map(|t| t.id.clone())
                    .unwrap_or_else(|| crate::chats::state::fallback_bot_thread_id(&sc.bot_id));
                let name = if sc.name.trim().is_empty() {
                    "Schedule".to_owned()
                } else {
                    sc.name.clone()
                };
                BotScheduleRowModel {
                    id: sc.id.clone(),
                    thread_id,
                    bot_name,
                    name,
                    cron: sc.cron.clone(),
                    enabled: sc.enabled,
                }
            })
            .collect();
        bot_schedules.sort_by(|a, b| {
            b.enabled
                .cmp(&a.enabled)
                .then_with(|| a.bot_name.cmp(&b.bot_name))
                .then_with(|| a.name.cmp(&b.name))
        });

        let mut recent_runs: Vec<ScheduledRunRowModel> = s
            .scheduled_runs
            .iter()
            .map(|r| ScheduledRunRowModel {
                id: r.id.clone(),
                workflow_name: r.workflow_name.clone(),
                rule_id: r.rule_id.clone(),
                state: r.state.clone(),
                card_id: r.card_id.clone(),
                created_at: r.updated_at,
            })
            .collect();
        recent_runs.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        recent_runs.truncate(20);

        SchedulesModel {
            schedules,
            bot_schedules,
            recent_runs,
        }
    })
}

fn status_pill(label_text: impl Into<SharedString>, tone: Tone) -> View {
    let (bg, fg) = tone_colors(tone);
    view().px_1p5().py_0p5().rounded_full().bg(bg).child(
        text(label_text.into())
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg),
    )
}

fn run_tone(state: &str) -> Tone {
    match state {
        "completed" => Tone::Success,
        "failed" | "blocked" => Tone::Danger,
        "running" | "starting" | "queued" => Tone::Info,
        _ => Tone::Neutral,
    }
}

/// Pushed `Schedules` page opened from mobile `Settings`.
pub fn pushed_page(ui: Ui, state: MobileState) -> impl IntoElement {
    let mut page = nav_page()
        .key("mobile-schedules")
        .title("Schedules")
        .header_large_title(false)
        .header_shadow_visible(false)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .hides_bottom_bar_when_pushed(true)
        .on_dismiss(move |_: &()| state.pop());

    if is_ios() {
        page = page.header_right_items(move || {
            vec![
                HeaderItem::symbol("arrow.clockwise")
                    .key("schedules-refresh")
                    .label("Refresh")
                    .on_press(move || {
                        trigger_haptic(Haptic::Selection);
                        crate::presenter::refresh(ui);
                    }),
            ]
        });
    } else if is_android() {
        page = page.header_right(
            press_target()
                .w(px(44.))
                .h(px(44.))
                .rounded_full()
                .items_center()
                .justify_center()
                .active(|s| s.opacity(0.65))
                .accessibility_label(Some(SharedString::from("Refresh Schedules")))
                .child(icon_tinted(Icon::Refresh, ACCENT).w(px(21.)).h(px(21.)))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    crate::presenter::refresh(ui);
                }),
        );
    } else {
        page = page.header(
            view()
                .w_full()
                .h(px(52.))
                .px_3()
                .relative()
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
                        .active(|s| s.opacity(0.65).scale(0.96))
                        .child(icon_tinted(Icon::Back, ACCENT).w(px(18.)).h(px(18.)))
                        .child(
                            text("Settings")
                                .text_size(px(15.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT),
                        )
                        .on_press(move |_: &()| state.pop()),
                )
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .px(px(96.))
                        .items_center()
                        .justify_center()
                        .pointer_events(PointerEvents::None)
                        .child(mobile_title("Schedules").truncate()),
                )
                .child(
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .w(px(44.))
                        .h(px(44.))
                        .rounded_full()
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.65).scale(0.94))
                        .accessibility_label(Some(SharedString::from("Refresh Schedules")))
                        .child(
                            view()
                                .w(px(34.))
                                .h(px(34.))
                                .rounded_full()
                                .bg(INSET)
                                .items_center()
                                .justify_center()
                                .pointer_events(PointerEvents::None)
                                .child(icon_tinted(Icon::Refresh, ACCENT).w(px(16.)).h(px(16.))),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            crate::presenter::refresh(ui);
                        }),
                ),
        );
    }

    page.child(screen(ui, state))
}

/// Schedules list body.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let model = computed(move || build_schedules_model(ui));

    scroll()
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(
            view()
                .w_full()
                .pt_2()
                .pb(px(40.))
                .gap_5()
                .child(offline_sync_banner(ui, state, None))
                .child(dynamic(move || {
                    let m = model.get();
                    if m.schedules.is_empty()
                        && m.bot_schedules.is_empty()
                        && m.recent_runs.is_empty()
                    {
                        return empty_state(Icon::Clock, Tone::Neutral, "No schedules", "", None)
                            .into_element();
                    }

                    let mut col = view().w_full().gap_5();

                    if !m.schedules.is_empty() {
                        let rows: Vec<AnyElement> = m
                            .schedules
                            .into_iter()
                            .map(|row| {
                                let sid = row.id.clone();
                                let meta = format!("{} · {}", row.project_name, row.cron);
                                view()
                                    .w_full()
                                    .px_4()
                                    .py_3()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .gap_0p5()
                                            .child(
                                                view()
                                                    .w_full()
                                                    .min_w(px(0.))
                                                    .overflow_hidden()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        mobile_title(format!(
                                                            "{} · {}",
                                                            row.workflow_name, row.rule_id
                                                        ))
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .truncate(),
                                                    )
                                                    .children((!row.enabled).then(|| {
                                                        status_pill("Paused", Tone::Neutral)
                                                            .flex_shrink_0()
                                                    })),
                                            )
                                            .child(mobile_footnote(meta).w_full().truncate()),
                                    )
                                    .child(
                                        mobile_inline_button("Run", Variant::Quiet, move |_| {
                                            trigger_haptic(Haptic::Selection);
                                            dispatch(
                                                ui,
                                                "schedule.run",
                                                json!({ "schedule_id": sid }),
                                            );
                                        })
                                        .disabled(move || ui.is_method_pending("schedule.run")),
                                    )
                                    .into_element()
                            })
                            .collect();

                        col = col.child(
                            view()
                                .w_full()
                                .gap_1()
                                .child(view().px_3().child(section_header("SCHEDULES", None)))
                                .child(hairline_divider())
                                .child(hairline_list_inset(rows, 16.0))
                                .child(hairline_divider()),
                        );
                    }

                    if !m.bot_schedules.is_empty() {
                        let count = m.bot_schedules.len();
                        let rows: Vec<AnyElement> = m
                            .bot_schedules
                            .into_iter()
                            .map(|row| {
                                let tid = row.thread_id.clone();
                                let sid = row.id.clone();
                                let enabled = row.enabled;
                                view()
                                    .w_full()
                                    .px_4()
                                    .py_2p5()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        press_target()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .min_h(px(44.))
                                            .justify_center()
                                            .overflow_hidden()
                                            .gap_0p5()
                                            .active(|s| s.opacity(0.7))
                                            .child(
                                                view()
                                                    .w_full()
                                                    .min_w(px(0.))
                                                    .overflow_hidden()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        view()
                                                            .w(px(7.))
                                                            .h(px(7.))
                                                            .rounded_full()
                                                            .flex_shrink_0()
                                                            .bg(if enabled {
                                                                SUCCESS
                                                            } else {
                                                                MUTED
                                                            }),
                                                    )
                                                    .child(
                                                        mobile_title(row.name)
                                                            .flex_1()
                                                            .min_w(px(0.))
                                                            .truncate(),
                                                    )
                                                    .child(
                                                        mobile_footnote(row.bot_name)
                                                            .flex_shrink_0(),
                                                    ),
                                            )
                                            .child(
                                                mobile_footnote(row.cron)
                                                    .w_full()
                                                    .font_family(MONO_FONT)
                                                    .truncate(),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                ui.chats.drawer_open.set(true);
                                                state.push_chat(tid.clone());
                                            }),
                                    )
                                    .child(
                                        view()
                                            .flex_shrink_0()
                                            .min_h(px(44.))
                                            .items_center()
                                            .justify_center()
                                            .child(mobile_switch(
                                                move || enabled,
                                                "Toggle schedule",
                                                move |next| {
                                                    crate::chats::state::toggle_bot_schedule(
                                                        ui,
                                                        sid.clone(),
                                                        next,
                                                    );
                                                },
                                            )),
                                    )
                                    .into_element()
                            })
                            .collect();

                        col = col.child(
                            view()
                                .w_full()
                                .gap_1()
                                .child(view().px_3().child(section_header(
                                    format!("BOT SCHEDULES · {count}"),
                                    None,
                                )))
                                .child(hairline_divider())
                                .child(hairline_list_inset(rows, 16.0))
                                .child(hairline_divider()),
                        );
                    }

                    if !m.recent_runs.is_empty() {
                        let rows: Vec<AnyElement> = m
                            .recent_runs
                            .into_iter()
                            .map(|run| {
                                let cid = run.card_id.clone();
                                let age = crate::components::activity::compact_duration(
                                    ui.now_ms().saturating_sub(run.created_at),
                                );
                                let title = format!("{} · {}", run.workflow_name, run.rule_id);
                                let tone = run_tone(&run.state);
                                press_target()
                                    .w_full()
                                    .px_4()
                                    .py_2p5()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .active(|s| s.bg(INSET))
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .gap_0p5()
                                            .child(
                                                text(title)
                                                    .text_size(px(15.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate(),
                                            )
                                            .child(mobile_footnote(age)),
                                    )
                                    .child(status_pill(run.state, tone))
                                    .on_press(move |_: &()| {
                                        if let Some(card_id) = cid.clone() {
                                            trigger_haptic(Haptic::Selection);
                                            state.push_card(card_id, CardSegment::Conversation);
                                        }
                                    })
                                    .into_element()
                            })
                            .collect();

                        col = col.child(
                            view()
                                .w_full()
                                .gap_1()
                                .child(view().px_3().child(section_header("RECENT RUNS", None)))
                                .child(hairline_divider())
                                .child(hairline_list_inset(rows, 16.0))
                                .child(hairline_divider()),
                        );
                    }

                    col.into_element()
                })),
        )
}
