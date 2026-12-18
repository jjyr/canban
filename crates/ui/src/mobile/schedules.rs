//! Mobile Schedules page (pushed from Settings): configured schedules, Bot schedules
//! (`Bot` scoped to `General` or a `Project`), schedule creation, and recent scheduled runs.
use super::{
    CardSegment, MobileState,
    chrome::{
        confirm_destructive, empty_state, hairline_divider, hairline_list_inset,
        ios_header_reconnect_item, is_ios, mobile_button, mobile_field, mobile_footnote,
        mobile_inline_button, mobile_pushed_header, mobile_sheet, mobile_switch, mobile_title,
        section_header, trigger_haptic,
    },
};
use crate::chats::state::{self as chat_state, strip_host_prefix};
use crate::presenter::*;
use canban_types::{BotSchedule, GLOBAL_PROJECT_ID, MAIN_BOT_ID, MAIN_THREAD_ID};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, element::header::HeaderItem, prelude::*};
use serde_json::json;
use std::{collections::BTreeSet, rc::Rc};

fn is_global_scope(scope_id: &str) -> bool {
    let bare = canban_types::unqualified_entity_id(scope_id.trim());
    canban_types::is_global_project_id(bare) || bare == "__global__"
}

#[derive(Clone, PartialEq)]
struct ScheduleRowModel {
    id: String,
    host_id: String,
    host_name: String,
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
    bot_label: String,
    host_name: String,
    scope_label: String,
    name: String,
    cron: String,
    enabled: bool,
}

#[derive(Clone, PartialEq)]
struct ScopeOption {
    id: String,
    host_id: String,
    label: String,
}

#[derive(Clone, PartialEq)]
struct BotOption {
    bot_id: String,
    host_id: String,
    label: String,
    offline: bool,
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
    is_multi_host: bool,
    schedules: Vec<ScheduleRowModel>,
    bot_schedules: Vec<BotScheduleRowModel>,
    recent_runs: Vec<ScheduledRunRowModel>,
    scopes: Vec<ScopeOption>,
    bots: Vec<BotOption>,
}

fn build_schedules_model(ui: Ui) -> SchedulesModel {
    let hosts = ui.hosts.get();
    ui.snapshot.with(|s| {
        let is_multi_host = chat_state::is_multi_host_workspace(s, &hosts);
        let project_name_for_host = |host_id: &str, pid: &str| -> String {
            if pid.trim().is_empty() || is_global_scope(pid) {
                return "General".to_owned();
            }
            s.projects
                .iter()
                .find(|p| {
                    p.id == pid
                        || (s.host_of(&p.id) == host_id
                            && strip_host_prefix(&p.id) == strip_host_prefix(pid))
                })
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "General".to_owned())
        };

        let mut schedules: Vec<ScheduleRowModel> = s
            .schedule_states
            .iter()
            .map(|st| {
                let host_id = {
                    let direct = s.host_of(&st.id);
                    if direct != "local" || s.entity_hosts.contains_key(&st.id) {
                        direct.to_owned()
                    } else {
                        s.project_host(&st.project_id).to_owned()
                    }
                };
                let host_name = chat_state::resolve_host_display_name(s, &hosts, &host_id);
                ScheduleRowModel {
                    id: st.id.clone(),
                    project_name: project_name_for_host(&host_id, &st.project_id),
                    host_id,
                    host_name,
                    workflow_name: st.workflow_name.clone(),
                    rule_id: st.rule_id.clone(),
                    cron: st.cron.clone(),
                    enabled: st.enabled,
                    last_scheduled_at: st.last_scheduled_at,
                }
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
                let sched_host = {
                    let direct = s.host_of(&sc.id);
                    if direct != "local" || s.entity_hosts.contains_key(&sc.id) {
                        direct.to_owned()
                    } else {
                        s.host_of(&sc.bot_id).to_owned()
                    }
                };
                let bare_bid = strip_host_prefix(&sc.bot_id);
                let matched_bot = s
                    .bots
                    .iter()
                    .find(|b| b.id == sc.bot_id && s.host_of(&b.id) == sched_host)
                    .or_else(|| {
                        s.bots.iter().find(|b| {
                            s.host_of(&b.id) == sched_host && strip_host_prefix(&b.id) == bare_bid
                        })
                    });
                let thread_id = if let Some(bot) = matched_bot {
                    chat_state::find_bot_primary_thread_id(s, bot)
                } else if chat_state::is_main_bot_id(&sc.bot_id) {
                    let found = chat_state::find_main_thread_id_for_host(s, &sched_host);
                    if found.trim().is_empty() {
                        MAIN_THREAD_ID.to_owned()
                    } else {
                        found
                    }
                } else {
                    let bare_tid = canban_types::bot_thread_id(bare_bid);
                    if sched_host != "local" && !sched_host.is_empty() {
                        canban_types::qualify_host_id(&sched_host, &bare_tid)
                    } else {
                        bare_tid
                    }
                };
                let bot_label = matched_bot
                    .map(chat_state::bot_display_name)
                    .unwrap_or_else(|| "Bot".to_owned());
                let host_name = chat_state::resolve_host_display_name(s, &hosts, &sched_host);
                let scope_label = sc
                    .scope_id
                    .as_deref()
                    .map(|sid| project_name_for_host(&sched_host, sid))
                    .unwrap_or_else(|| "General".to_owned());
                let name = if sc.name.trim().is_empty() {
                    "Schedule".to_owned()
                } else {
                    sc.name.clone()
                };
                BotScheduleRowModel {
                    id: sc.id.clone(),
                    thread_id,
                    bot_label,
                    host_name,
                    scope_label,
                    name,
                    cron: sc.cron.clone(),
                    enabled: sc.enabled,
                }
            })
            .collect();
        bot_schedules.sort_by(|a, b| {
            b.enabled
                .cmp(&a.enabled)
                .then_with(|| a.scope_label.cmp(&b.scope_label))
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

        let operating_host = chat_state::operating_host_id(&hosts, s);
        let mut scopes = vec![ScopeOption {
            id: GLOBAL_PROJECT_ID.to_owned(),
            host_id: String::new(),
            label: "General".to_owned(),
        }];
        for proj in &s.projects {
            scopes.push(ScopeOption {
                id: proj.id.clone(),
                host_id: s.project_host(&proj.id).to_owned(),
                label: proj.name.clone(),
            });
        }

        let proj = chat_state::collect_multihost_bots(s, &hosts, "");
        let mut bots: Vec<BotOption> = proj
            .primary
            .into_iter()
            .chain(proj.other_host_bots)
            .map(|p| {
                let label = if is_multi_host && !p.host_name.trim().is_empty() {
                    format!("{} · {}", p.display_name, p.host_name)
                } else {
                    p.display_name
                };
                BotOption {
                    bot_id: p.bot_id,
                    host_id: p.host_id,
                    label,
                    offline: p.host_offline,
                }
            })
            .collect();
        if bots.is_empty() {
            let op = if operating_host.is_empty() {
                "local".to_owned()
            } else {
                operating_host
            };
            bots.push(BotOption {
                bot_id: MAIN_BOT_ID.to_owned(),
                host_id: op,
                label: "Bot".to_owned(),
                offline: false,
            });
        }

        SchedulesModel {
            is_multi_host,
            schedules,
            bot_schedules,
            recent_runs,
            scopes,
            bots,
        }
    })
}

fn schedule_scope_chip(
    title: impl Into<String>,
    selected: impl Fn() -> bool + 'static,
    press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    compact_segment(title, None, selected, press)
        .min_h(px(44.))
        .min_w(px(44.))
        .px_3()
        .rounded(px(8.))
        .active(|s| s.opacity(0.72))
}

fn new_schedule_sheet_body(
    ui: Ui,
    scopes: Memo<Vec<ScopeOption>>,
    bots: Memo<Vec<BotOption>>,
    open: Signal<bool>,
) -> impl IntoElement {
    let initial_bot = bots.with_untracked(|list| {
        list.iter()
            .find(|b| !b.offline)
            .or_else(|| list.first())
            .cloned()
    });
    let initial_bot_id = initial_bot
        .as_ref()
        .map(|b| b.bot_id.clone())
        .unwrap_or_else(|| MAIN_BOT_ID.to_owned());
    let initial_bot_host = initial_bot
        .as_ref()
        .map(|b| b.host_id.clone())
        .unwrap_or_else(|| "local".to_owned());

    let bot_id_sig = signal(initial_bot_id);
    let bot_host_sig = signal(initial_bot_host);
    let scope_sig = signal(GLOBAL_PROJECT_ID.to_owned());
    let name_sig = signal(String::new());
    let cron_sig = signal("0 9 * * *".to_owned());
    let prompt_sig = signal(String::new());
    let busy_sig = signal(false);
    let err_sig = signal(String::new());
    let offline_note = signal(String::new());

    let submit = move || {
        let nm = name_sig.get_untracked().trim().to_owned();
        let cr = cron_sig.get_untracked().trim().to_owned();
        let pr = prompt_sig.get_untracked().trim().to_owned();
        let sc_id = scope_sig.get_untracked();
        let target_bot_id = bot_id_sig.get_untracked();
        let target_host = bot_host_sig.get_untracked();
        if nm.is_empty() || cr.is_empty() || pr.is_empty() {
            err_sig.set("Name, cron, and prompt are required".into());
            return;
        }
        if busy_sig.get_untracked() {
            return;
        }
        trigger_haptic(Haptic::Selection);
        err_sig.set(String::new());
        offline_note.set(String::new());

        if !ui.has_rpc_dispatcher() {
            let now_ms = ui.now_ms();
            let sched = BotSchedule {
                id: format!("bsched-local-{now_ms}"),
                bot_id: target_bot_id,
                scope_id: Some(sc_id),
                name: nm,
                cron: cr,
                timezone: None,
                prompt: pr,
                enabled: true,
                next_run_at: None,
                last_run_at: None,
                last_status: None,
                created_at: now_ms,
                updated_at: now_ms,
            };
            ui.snapshot.update(|s| {
                if !target_host.is_empty() && target_host != "local" {
                    s.entity_hosts.insert(sched.id.clone(), target_host.clone());
                }
                s.bot_schedules.push(sched);
            });
            let _ = open.try_set(false);
            ui.notify("Schedule created");
            return;
        }

        busy_sig.set(true);
        let mut params = json!({
            "bot_id": target_bot_id,
            "scope_id": sc_id,
            "name": nm,
            "cron": cr,
            "prompt": pr,
            "enabled": true,
        });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        dispatch_complete_concurrent(ui, "bot.schedule.create", params, move |res| {
            let _ = busy_sig.try_set(false);
            match res {
                Ok(_) => {
                    let _ = open.try_set(false);
                    crate::presenter::refresh(ui);
                    ui.notify("Schedule created");
                }
                Err(err) => {
                    if !err_sig.try_set(err.clone()) {
                        ui.notify_error(format!("Failed to create schedule: {err}"));
                    }
                }
            }
        });
    };

    view()
        .w_full()
        .gap_4()
        .child(when(
            move || !err_sig.with(String::is_empty),
            move || notice(move || err_sig.get(), Tone::Danger),
        ))
        .child(dynamic(move || {
            let opts = bots.get();
            if opts.len() <= 1 {
                return view().into_element();
            }
            let mut chips = view().flex_row().flex_wrap().gap_1p5();
            for opt in opts {
                let bid = opt.bot_id.clone();
                let bid_cmp = opt.bot_id.clone();
                let hid = opt.host_id.clone();
                let label_offline = opt.label.clone();
                let offline = opt.offline;
                let mut chip = schedule_scope_chip(
                    opt.label,
                    move || bot_id_sig.with(|cur| cur == &bid_cmp),
                    move |_| {
                        trigger_haptic(Haptic::Selection);
                        if offline {
                            offline_note.set(format!("{label_offline} · Offline"));
                            return;
                        }
                        offline_note.set(String::new());
                        if bot_host_sig.get_untracked() != hid {
                            scope_sig.set(GLOBAL_PROJECT_ID.to_owned());
                        }
                        bot_id_sig.set(bid.clone());
                        bot_host_sig.set(hid.clone());
                    },
                );
                if offline {
                    chip = chip.opacity(0.5);
                }
                chips = chips.child(chip);
            }
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("BOT", None))
                .child(chips)
                .child(when(
                    move || !offline_note.with(String::is_empty),
                    move || notice(move || offline_note.get(), Tone::Attention),
                ))
                .into_element()
        }))
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("SCOPE", None))
                .child(dynamic(move || {
                    let cur_host = bot_host_sig.get();
                    let opts: Vec<ScopeOption> = scopes
                        .get()
                        .into_iter()
                        .filter(|opt| opt.host_id.is_empty() || opt.host_id == cur_host)
                        .collect();
                    let mut chips = view().flex_row().flex_wrap().gap_1p5();
                    for opt in opts {
                        let oid = opt.id.clone();
                        let oid_cmp = opt.id.clone();
                        chips = chips.child(schedule_scope_chip(
                            opt.label,
                            move || scope_sig.with(|cur| cur == &oid_cmp),
                            move |_| {
                                trigger_haptic(Haptic::Selection);
                                scope_sig.set(oid.clone());
                            },
                        ));
                    }
                    chips
                })),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("NAME", None))
                .child(mobile_field(name_sig, "Schedule name")),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("CRON", None))
                .child(mobile_field(cron_sig, "0 9 * * *")),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("PROMPT", None))
                .child(
                    mobile_field(prompt_sig, "Prompt")
                        .multiline(true)
                        .min_h(px(84.)),
                ),
        )
        .child(
            mobile_button("Create Schedule", Variant::Primary, move |_| submit()).disabled(
                move || {
                    busy_sig.get()
                        || name_sig.with(|s| s.trim().is_empty())
                        || cron_sig.with(|s| s.trim().is_empty())
                        || prompt_sig.with(|s| s.trim().is_empty())
                },
            ),
        )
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
    let create_open = signal(false);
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
            let mut items = vec![
                HeaderItem::symbol("plus")
                    .key("schedules-create")
                    .label("New Schedule")
                    .on_press(move || {
                        trigger_haptic(Haptic::Selection);
                        create_open.set(true);
                    }),
                HeaderItem::symbol("arrow.clockwise")
                    .key("schedules-refresh")
                    .label("Refresh")
                    .on_press(move || {
                        trigger_haptic(Haptic::Selection);
                        crate::presenter::refresh(ui);
                    }),
            ];
            if let Some(item) = ios_header_reconnect_item(ui, state, None) {
                items.push(item);
            }
            items
        });
    } else {
        let trailing = view()
            .flex_row()
            .items_center()
            .gap_0p5()
            .flex_shrink_0()
            .child(
                press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .w(px(44.))
                    .h(px(44.))
                    .rounded_full()
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.65).scale(0.94))
                    .accessibility_label(Some(SharedString::from("New Schedule")))
                    .child(
                        view()
                            .w(px(34.))
                            .h(px(34.))
                            .rounded_full()
                            .bg(ACCENT_FILL)
                            .items_center()
                            .justify_center()
                            .pointer_events(PointerEvents::None)
                            .child(icon_tinted(Icon::Plus, ON_ACCENT).w(px(16.)).h(px(16.))),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        create_open.set(true);
                    }),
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
            )
            .into_element();
        page = page.header(mobile_pushed_header(
            ui,
            state,
            None,
            "Settings",
            move || state.pop(),
            mobile_title("Schedules").truncate().min_w(px(0.)),
            Some(trailing),
        ));
    }

    page.child(screen_with_create(ui, state, create_open))
}

/// Schedules list body.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let create_open = signal(false);
    screen_with_create(ui, state, create_open)
}

fn screen_with_create(ui: Ui, state: MobileState, create_open: Signal<bool>) -> impl IntoElement {
    let model = computed(move || build_schedules_model(ui));
    let scopes = computed(move || model.get().scopes);
    let bots = computed(move || model.get().bots);
    let running_ids: Signal<BTreeSet<String>> = signal(BTreeSet::new());

    let list_view = scroll()
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(
            view()
                .w_full()
                .pt_2()
                .pb(move || px(safe_area().bottom.0.max(40.)))
                .gap_5()
                .child(dynamic(move || {
                    let m = model.get();
                    if m.schedules.is_empty()
                        && m.bot_schedules.is_empty()
                        && m.recent_runs.is_empty()
                    {
                        let add_btn =
                            mobile_inline_button("New Schedule", Variant::Primary, move |_| {
                                trigger_haptic(Haptic::Selection);
                                create_open.set(true);
                            })
                            .into_element();
                        return empty_state(
                            Icon::Clock,
                            Tone::Neutral,
                            "No schedules",
                            "",
                            Some(add_btn),
                        )
                        .into_element();
                    }

                    let is_multi_host = m.is_multi_host;
                    let mut col = view().w_full().gap_5();

                    if !m.schedules.is_empty() {
                        let rows: Vec<AnyElement> = m
                            .schedules
                            .into_iter()
                            .map(|row| {
                                let sid = row.id.clone();
                                let sid_dis = row.id.clone();
                                let sid_toggle = row.id.clone();
                                let shost = row.host_id.clone();
                                let shost_toggle = row.host_id.clone();
                                let enabled = row.enabled;
                                let meta = if is_multi_host && !row.host_name.trim().is_empty() {
                                    format!(
                                        "{} · {} · {}",
                                        row.project_name, row.host_name, row.cron
                                    )
                                } else {
                                    format!("{} · {}", row.project_name, row.cron)
                                };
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
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                mobile_inline_button(
                                                    "Run",
                                                    Variant::Quiet,
                                                    move |_| {
                                                        if running_ids
                                                            .with_untracked(|s| s.contains(&sid))
                                                        {
                                                            return;
                                                        }
                                                        trigger_haptic(Haptic::Selection);
                                                        let run_sid = sid.clone();
                                                        running_ids.update(|s| {
                                                            s.insert(run_sid.clone());
                                                        });
                                                        let mut params =
                                                            json!({ "schedule_id": run_sid });
                                                        if !shost.is_empty() {
                                                            params["host_id"] = json!(&shost);
                                                        }
                                                        dispatch_complete_concurrent(
                                                            ui,
                                                            "schedule.run",
                                                            params,
                                                            move |res| {
                                                                if let Some(mut set) =
                                                                    running_ids.try_get()
                                                                {
                                                                    set.remove(&run_sid);
                                                                    let _ =
                                                                        running_ids.try_set(set);
                                                                }
                                                                match res {
                                                                    Ok(_) => {
                                                                        ui.notify(
                                                                            "Schedule triggered",
                                                                        );
                                                                        crate::presenter::refresh(
                                                                            ui,
                                                                        );
                                                                    }
                                                                    Err(err) => {
                                                                        ui.notify_error(format!(
                                                                            "Failed to run schedule: {err}"
                                                                        ));
                                                                    }
                                                                }
                                                            },
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    running_ids.with(|s| s.contains(&sid_dis))
                                                }),
                                            )
                                            .child(mobile_switch(
                                                move || enabled,
                                                "Toggle workflow schedule",
                                                move |next| {
                                                    if !ui.has_rpc_dispatcher() {
                                                        let target_id = sid_toggle.clone();
                                                        ui.snapshot.update(|s| {
                                                            if let Some(st) = s
                                                                .schedule_states
                                                                .iter_mut()
                                                                .find(|x| x.id == target_id)
                                                            {
                                                                st.enabled = next;
                                                            }
                                                        });
                                                        ui.notify(if next {
                                                            "Schedule enabled"
                                                        } else {
                                                            "Schedule paused"
                                                        });
                                                        return;
                                                    }
                                                    let op_id = ui.begin_in_flight(
                                                        sid_toggle.clone(),
                                                        InFlightMutationKind::ScheduleToggle {
                                                            enabled: next,
                                                        },
                                                    );
                                                    let mut params = json!({
                                                        "schedule_id": sid_toggle,
                                                        "enabled": next,
                                                    });
                                                    if !shost_toggle.is_empty() {
                                                        params["host_id"] = json!(&shost_toggle);
                                                    }
                                                    dispatch_complete_concurrent(
                                                        ui,
                                                        "schedule.toggle",
                                                        params,
                                                        move |res| match res {
                                                            Ok(_) => {
                                                                ui.finish_in_flight(
                                                                    op_id, true, None,
                                                                );
                                                                ui.notify(if next {
                                                                    "Schedule enabled"
                                                                } else {
                                                                    "Schedule paused"
                                                                });
                                                                crate::presenter::refresh(ui);
                                                            }
                                                            Err(err) => {
                                                                ui.finish_in_flight(
                                                                    op_id,
                                                                    false,
                                                                    Some(format!(
                                                                        "Failed to update schedule: {err}"
                                                                    )),
                                                                );
                                                            }
                                                        },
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
                                let sid_run = row.id.clone();
                                let sid_del = row.id.clone();
                                let del_name = row.name.clone();
                                let enabled = row.enabled;
                                let scope_tag = if is_multi_host && !row.host_name.trim().is_empty()
                                {
                                    format!(
                                        "{} · {} · {}",
                                        row.bot_label, row.host_name, row.scope_label
                                    )
                                } else {
                                    format!("{} · {}", row.bot_label, row.scope_label)
                                };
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
                                                        mobile_footnote(scope_tag).flex_shrink_0(),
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
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .child(mobile_inline_button(
                                                "Run",
                                                Variant::Quiet,
                                                move |_| {
                                                    crate::chats::state::run_bot_schedule(
                                                        ui,
                                                        sid_run.clone(),
                                                    );
                                                },
                                            ))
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
                                            ))
                                            .child(
                                                press_target()
                                                    .app_class(
                                                        canban_ui_kit::motion::CONTROL_TRANSITION,
                                                    )
                                                    .w(px(44.))
                                                    .h(px(44.))
                                                    .min_w(px(44.))
                                                    .min_h(px(44.))
                                                    .rounded(px(8.))
                                                    .items_center()
                                                    .justify_center()
                                                    .active(|s| s.opacity(0.65).scale(0.94))
                                                    .accessibility_label(Some(SharedString::from(
                                                        "Delete schedule",
                                                    )))
                                                    .child(
                                                        icon_tinted(Icon::Close, DANGER)
                                                            .w(px(16.))
                                                            .h(px(16.)),
                                                    )
                                                    .on_press(move |_: &()| {
                                                        trigger_haptic(Haptic::Selection);
                                                        let del_id = sid_del.clone();
                                                        confirm_destructive(
                                                            ui,
                                                            format!("Delete {del_name}?"),
                                                            "This bot schedule will be removed.",
                                                            "Delete",
                                                            move || {
                                                                crate::chats::state::delete_bot_schedule(
                                                                    ui,
                                                                    del_id.clone(),
                                                                );
                                                            },
                                                        );
                                                    }),
                                            ),
                                    )
                                    .into_element()
                            })
                            .collect();

                        let add_bot_sched = press_target()
                            .w(px(44.))
                            .h(px(44.))
                            .rounded(px(8.))
                            .items_center()
                            .justify_center()
                            .active(|s| s.bg(INSET).opacity(0.72))
                            .accessibility_label(Some(SharedString::from("New Bot schedule")))
                            .child(icon_tinted(Icon::Plus, ACCENT).w(px(18.)).h(px(18.)))
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                create_open.set(true);
                            })
                            .into_element();

                        col = col.child(
                            view()
                                .w_full()
                                .gap_1()
                                .child(view().px_3().child(section_header(
                                    format!("BOT SCHEDULES · {count}"),
                                    Some(add_bot_sched),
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
                                    .min_h(px(44.))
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
                                            .overflow_hidden()
                                            .gap_0p5()
                                            .child(
                                                text(title)
                                                    .text_size(px(15.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            )
                                            .child(mobile_footnote(age)),
                                    )
                                    .child(status_pill(run.state, tone).flex_shrink_0())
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
        );

    view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(list_view)
        .child(dynamic(move || {
            if create_open.get() {
                let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                    let _ = create_open.try_set(false);
                });
                mobile_sheet(
                    "New Schedule".into(),
                    false,
                    close_cb,
                    new_schedule_sheet_body(ui, scopes, bots, create_open),
                )
                .into_element()
            } else {
                view().hidden().into_element()
            }
        }))
}
