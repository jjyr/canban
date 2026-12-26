//! Mobile Insights minimal read-only summary page (pushed from Settings).
//!
//! Reuses `crate::insights::model` and `crate::insights::refresh_data_for_mobile` with zero
//! duplicated aggregation math and zero custom SVG charts. Flat hairline hierarchy, 44pt
//! minimum touch targets, segmented control (`Overview | Tokens | Effort`).

use super::{
    CardSegment, MobileState,
    chrome::{
        empty_state, ios_header_reconnect_item, is_ios, mobile_footnote, mobile_pushed_header,
        mobile_title, section_header, trigger_haptic,
    },
};
use crate::insights::model::{
    Dashboard, EffortGroup, RangeWindow, compute_leverage, compute_leverage_delta,
    format_duration_compact, format_leverage, format_leverage_delta, format_tokens_compact,
};
use crate::presenter::*;
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, prelude::*};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MobileInsightsTab {
    #[default]
    Overview,
    Tokens,
    Effort,
}

fn seg_button(label_txt: &'static str, active: bool, on_click: impl Fn() + 'static) -> AnyElement {
    press_target()
        .flex_1()
        .min_h(px(36.))
        .px_2()
        .rounded(px(7.))
        .bg(if active {
            SURFACE.resolve()
        } else {
            CLEAR.resolve()
        })
        .items_center()
        .justify_center()
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            on_click();
        })
        .child(
            text(label_txt)
                .text_size(px(12.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active { TEXT } else { MUTED }),
        )
        .into_element()
}

fn kpi_cell(
    title: &'static str,
    val: String,
    val_color: ThemeColor,
    secondary: Option<(String, ThemeColor)>,
    left_divider: bool,
) -> View {
    let mut val_row = view().flex_row().items_baseline().gap_1p5().child(
        text(val)
            .font_family(MONO_FONT)
            .tabular_nums()
            .text_size(px(16.))
            .font_weight(FontWeight::BOLD)
            .text_color(val_color),
    );
    if let Some((sec_txt, sec_col)) = secondary {
        val_row = val_row.child(
            text(sec_txt)
                .font_family(MONO_FONT)
                .tabular_nums()
                .text_size(px(11.5))
                .text_color(sec_col),
        );
    }
    let mut cell = view()
        .flex_1()
        .min_w(px(0.))
        .py_2p5()
        .px_3()
        .gap_1()
        .child(
            text(title)
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(MUTED),
        )
        .child(val_row);
    if left_divider {
        cell = cell.border_l_1().border_color(BORDER_SUBTLE);
    }
    cell
}

fn render_kpi_strip(dash: &Dashboard) -> View {
    let t = &dash.time_totals;
    let lev = compute_leverage(t.agent_total_ms, t.dwell_total_ms);
    let lev_delta = compute_leverage_delta(
        t.agent_total_ms,
        t.dwell_total_ms,
        t.prev_agent_total_ms,
        t.prev_dwell_total_ms,
        dash.baseline_known,
    );
    let lev_sec = lev_delta.filter(|d| d.abs() >= 0.05).map(|d| {
        (
            format_leverage_delta(d),
            if d > 0.0 { SUCCESS } else { ATTENTION },
        )
    });

    let eff = &dash.task_effort;
    let fp_val = eff
        .first_pass_rate_pct()
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "—".into());
    let fp_col = match eff.first_pass_rate_pct() {
        Some(p) if p >= 80 => SUCCESS,
        Some(_) => ATTENTION,
        None => MUTED,
    };
    let fp_sec =
        (eff.resolved > 0).then(|| (format!("{}/{}", eff.first_pass, eff.resolved), MUTED));

    let tu = &dash.token_usage;
    let cache_val = tu
        .totals
        .usage()
        .cache_hit_ratio()
        .map(|r| format!("{:.1}%", r * 100.0))
        .unwrap_or_else(|| "—".into());
    let cache_col = if tu.totals.usage().cache_hit_ratio().is_some() {
        ACCENT
    } else {
        MUTED
    };

    let ctx = &tu.context_totals;
    let ctx_val = ctx
        .near_limit_ratio()
        .map(|r| format!("{:.0}%", r * 100.0))
        .unwrap_or_else(|| "—".into());
    let ctx_col = match ctx.near_limit_ratio() {
        Some(r) if r >= 0.40 => DANGER,
        Some(r) if r >= 0.20 => ATTENTION,
        Some(_) => TEXT,
        None => MUTED,
    };
    let ctx_sec =
        (ctx.samples > 0).then(|| (format!("{}/{}", ctx.near_limit_turns, ctx.samples), MUTED));

    view()
        .w_full()
        .border_t_1()
        .border_b_1()
        .border_color(BORDER_SUBTLE)
        .child(
            view()
                .w_full()
                .flex_row()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .child(kpi_cell(
                    "Leverage",
                    format_leverage(lev),
                    TEXT,
                    lev_sec,
                    false,
                ))
                .child(kpi_cell("First-Pass", fp_val, fp_col, fp_sec, true)),
        )
        .child(
            view()
                .w_full()
                .flex_row()
                .child(kpi_cell("Cache Hit", cache_val, cache_col, None, false))
                .child(kpi_cell("Context ≥80%", ctx_val, ctx_col, ctx_sec, true)),
        )
}

fn render_overview_tab(dash: &Dashboard) -> View {
    let mut out = view().w_full().gap_4();

    // Projects leverage list
    let mut projects = dash.project_stats.clone();
    projects.sort_by(|a, b| {
        b.total_time_ms()
            .cmp(&a.total_time_ms())
            .then_with(|| a.name.cmp(&b.name))
    });
    out = out.child(view().px_4().child(section_header("PROJECTS", None)));
    if projects.is_empty() {
        out = out.child(empty_state(
            Icon::Insights,
            Tone::Neutral,
            "No project activity",
            "",
            None,
        ));
    } else {
        let rows: Vec<AnyElement> = projects
            .into_iter()
            .map(|p| {
                let total_ms = p.total_time_ms();
                let lev = compute_leverage(p.agent_ms, p.dwell_ms);
                let delta = compute_leverage_delta(
                    p.agent_ms,
                    p.dwell_ms,
                    p.prev_agent_ms,
                    p.prev_dwell_ms,
                    dash.baseline_known,
                );
                let mut right = view()
                    .flex_row()
                    .items_baseline()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(
                        text(format_leverage(lev))
                            .font_family(MONO_FONT)
                            .tabular_nums()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT),
                    );
                if let Some(d) = delta
                    && d.abs() >= 0.05
                {
                    right = right.child(
                        text(format_leverage_delta(d))
                            .font_family(MONO_FONT)
                            .tabular_nums()
                            .text_size(px(11.5))
                            .text_color(if d > 0.0 { SUCCESS } else { ATTENTION }),
                    );
                }
                view()
                    .w_full()
                    .min_h(px(48.))
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(BORDER_SUBTLE)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_0p5()
                            .child(
                                text(p.name)
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(TEXT)
                                    .truncate(),
                            )
                            .child(mobile_footnote(format!(
                                "{} · {} tasks · {} merged",
                                format_duration_compact(total_ms),
                                p.agent_runs,
                                p.merged,
                            ))),
                    )
                    .child(right)
                    .into_element()
            })
            .collect();
        out = out.child(view().w_full().children(rows));
    }

    // Machines leverage list
    if !dash.host_stats.is_empty() {
        out = out.child(view().px_4().child(section_header("MACHINES", None)));
        let rows: Vec<AnyElement> = dash
            .host_stats
            .iter()
            .map(|h| {
                let lev = compute_leverage(h.agent_ms, h.dwell_ms);
                view()
                    .w_full()
                    .min_h(px(48.))
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(BORDER_SUBTLE)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_0p5()
                            .child(
                                text(h.name.clone())
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if h.offline { MUTED } else { TEXT })
                                    .truncate(),
                            )
                            .child(mobile_footnote(format!(
                                "{} · {} merged",
                                format_duration_compact(h.total_time_ms()),
                                h.merged,
                            ))),
                    )
                    .child(
                        text(format_leverage(lev))
                            .font_family(MONO_FONT)
                            .tabular_nums()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT),
                    )
                    .into_element()
            })
            .collect();
        out = out.child(view().w_full().children(rows));
    }

    out
}

fn render_tokens_tab(state: MobileState, dash: &Dashboard) -> View {
    let tu = &dash.token_usage;
    if tu.is_empty() {
        return empty_state(Icon::Insights, Tone::Neutral, "No token usage", "", None);
    }
    let mut out = view().w_full().gap_4();

    if let Some(sub_share) = tu.split.subagent_share() {
        let main_pct = ((1.0 - sub_share) * 100.0).round() as usize;
        let sub_pct = (sub_share * 100.0).round() as usize;
        out = out
            .child(
                view()
                    .px_4()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_header("MAIN / SUBAGENT", None))
                    .child(mobile_footnote(format!(
                        "Main {main_pct}% · Sub {sub_pct}%"
                    ))),
            )
            .child(
                view().px_4().child(
                    view()
                        .w_full()
                        .h(px(8.))
                        .rounded(px(4.))
                        .bg(INSET)
                        .overflow_hidden()
                        .flex_row()
                        .child(
                            view()
                                .flex_grow((1.0 - sub_share).max(0.0) as f32)
                                .basis(px(0.))
                                .h_full()
                                .bg(ACCENT),
                        )
                        .child(
                            view()
                                .flex_grow(sub_share.max(0.0) as f32)
                                .basis(px(0.))
                                .h_full()
                                .bg(ATTENTION),
                        ),
                ),
            );
    }

    out = out.child(view().px_4().child(section_header("MODELS", None)));
    let model_rows: Vec<AnyElement> = tu
        .by_model
        .iter()
        .map(|m| {
            let u = m.usage();
            let cache_txt = u
                .cache_hit_ratio()
                .map(|r| format!("{:.0}%", r * 100.0))
                .unwrap_or_else(|| "—".into());
            let ctx_txt = m
                .context
                .avg_fill_ratio()
                .map(|r| format!("{:.0}%", r * 100.0))
                .unwrap_or_else(|| "—".into());
            view()
                .w_full()
                .min_h(px(46.))
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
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
                            text(m.model.clone())
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate(),
                        )
                        .child(mobile_footnote(format!(
                            "{} tok · Context {ctx_txt}",
                            format_tokens_compact(u.total_tokens()),
                        ))),
                )
                .child(
                    text(cache_txt)
                        .font_family(MONO_FONT)
                        .tabular_nums()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ACCENT),
                )
                .into_element()
        })
        .collect();
    out = out.child(view().w_full().children(model_rows));

    if !tu.turn_decay.is_empty() {
        out = out.child(view().px_4().child(section_header("TURN DECAY", None)));
        let cells: Vec<AnyElement> = (0..5)
            .map(|idx| {
                let pct = tu
                    .turn_decay
                    .get(idx)
                    .and_then(|b| b.cache_hit_ratio())
                    .map(|r| format!("{:.0}%", r * 100.0))
                    .unwrap_or_else(|| "—".into());
                view()
                    .flex_1()
                    .items_center()
                    .gap_0p5()
                    .child(
                        text(pct)
                            .font_family(MONO_FONT)
                            .tabular_nums()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if idx == 0 { MUTED } else { TEXT }),
                    )
                    .child(mobile_footnote(canban_types::TURN_DECAY_LABELS[idx]))
                    .into_element()
            })
            .collect();
        out = out.child(view().px_4().flex_row().gap_2().children(cells));
    }

    if !tu.top_cache_busters.is_empty() {
        out = out.child(
            view()
                .px_4()
                .child(section_header("TOP CACHE-BUSTERS", None)),
        );
        let rows: Vec<AnyElement> = tu
            .top_cache_busters
            .iter()
            .take(10)
            .map(|b| {
                let warm_pct = b
                    .warm_cache_hit_ratio()
                    .map(|r| format!("{:.0}%", r * 100.0))
                    .unwrap_or_else(|| "—".into());
                let row = view()
                    .w_full()
                    .min_h(px(48.))
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(BORDER_SUBTLE)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_0p5()
                            .child(
                                text(b.title.clone())
                                    .text_size(px(13.5))
                                    .text_color(if b.navigable { TEXT } else { MUTED })
                                    .truncate(),
                            )
                            .child(mobile_footnote(format!(
                                "{} · Warm {warm_pct}",
                                b.primary_model
                            ))),
                    )
                    .child(
                        text(format_tokens_compact(b.warm_uncached_input))
                            .font_family(MONO_FONT)
                            .tabular_nums()
                            .text_size(px(12.5))
                            .text_color(ATTENTION),
                    );
                if b.navigable {
                    let cid_opt = b.card_id.clone();
                    let tid = b.thread_id.clone();
                    press_target()
                        .w_full()
                        .active(|s| s.opacity(0.72))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            if let Some(cid) = cid_opt.clone() {
                                state.push_card(cid, CardSegment::Conversation);
                            } else {
                                state.push_chat(tid.clone());
                            }
                        })
                        .child(row)
                        .into_element()
                } else {
                    row.into_element()
                }
            })
            .collect();
        out = out.child(view().w_full().children(rows));
    }

    out
}

fn render_effort_tab(ui: Ui, dash: &Dashboard) -> View {
    let eff = &dash.task_effort;
    if eff.is_empty() {
        return empty_state(Icon::Insights, Tone::Neutral, "No resolved tasks", "", None);
    }
    let group = ui.insights.effort_group.get();
    let rows = match group {
        EffortGroup::Project => &eff.by_project,
        EffortGroup::Model => &eff.by_model,
        EffortGroup::Runtime => &eff.by_runtime,
    };

    let picker = view().px_4().child(
        view()
            .w_full()
            .p_0p5()
            .rounded(px(9.))
            .bg(INSET)
            .flex_row()
            .gap_0p5()
            .child(seg_button(
                "Project",
                group == EffortGroup::Project,
                move || {
                    ui.insights.effort_group.set(EffortGroup::Project);
                },
            ))
            .child(seg_button(
                "Model",
                group == EffortGroup::Model,
                move || {
                    ui.insights.effort_group.set(EffortGroup::Model);
                },
            ))
            .child(seg_button(
                "Runtime",
                group == EffortGroup::Runtime,
                move || {
                    ui.insights.effort_group.set(EffortGroup::Runtime);
                },
            )),
    );

    let list_rows: Vec<AnyElement> = rows
        .iter()
        .map(|r| {
            let fp = r
                .first_pass_rate_pct()
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".into());
            let fp_col = match r.first_pass_rate_pct() {
                Some(p) if p >= 80 => SUCCESS,
                Some(_) => ATTENTION,
                None => MUTED,
            };
            let tok = r
                .median_tokens
                .map(format_tokens_compact)
                .unwrap_or_else(|| "—".into());
            let turns = r
                .median_turns
                .map(|t| format!("{t}t"))
                .unwrap_or_else(|| "—".into());
            let dur = r
                .median_agent_ms
                .map(format_duration_compact)
                .unwrap_or_else(|| "—".into());
            view()
                .w_full()
                .min_h(px(48.))
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .gap_0p5()
                        .child(
                            text(r.label.clone())
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate(),
                        )
                        .child(mobile_footnote(format!(
                            "{} resolved · {tok} · {turns} · {dur}",
                            r.resolved
                        ))),
                )
                .child(
                    text(fp)
                        .font_family(MONO_FONT)
                        .tabular_nums()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(fp_col),
                )
                .into_element()
        })
        .collect();

    view()
        .w_full()
        .gap_3()
        .child(picker)
        .child(view().w_full().children(list_rows))
}

pub fn pushed_page(ui: Ui, state: MobileState) -> impl IntoElement {
    let active_tab = signal(MobileInsightsTab::Overview);
    let visit_seq = stored(0u64);

    effect(move || {
        let _range = ui.insights.range.get();
        let _hosts = ui.hosts.get();
        let seq = visit_seq.with(|s| {
            *s = s.wrapping_add(1);
            *s
        });
        crate::insights::refresh_data_for_mobile(ui, seq);
    });

    let body = scroll()
        .flex_1()
        .min_h(px(0.))
        .child(view().w_full().pb_8().gap_3().child(dynamic(move || {
            let range = ui.insights.range.get();
            let tab = active_tab.get();

            let range_bar = view().px_4().pt_2().child(
                view()
                    .w_full()
                    .p_0p5()
                    .rounded(px(9.))
                    .bg(INSET)
                    .flex_row()
                    .gap_0p5()
                    .child(seg_button("14D", range == RangeWindow::Days14, move || {
                        ui.insights.range.set(RangeWindow::Days14);
                    }))
                    .child(seg_button("30D", range == RangeWindow::Days30, move || {
                        ui.insights.range.set(RangeWindow::Days30);
                    }))
                    .child(seg_button("90D", range == RangeWindow::Days90, move || {
                        ui.insights.range.set(RangeWindow::Days90);
                    })),
            );

            let tab_bar = view().px_4().child(
                view()
                    .w_full()
                    .p_0p5()
                    .rounded(px(9.))
                    .bg(INSET)
                    .flex_row()
                    .gap_0p5()
                    .child(seg_button(
                        "Overview",
                        tab == MobileInsightsTab::Overview,
                        move || active_tab.set(MobileInsightsTab::Overview),
                    ))
                    .child(seg_button(
                        "Tokens",
                        tab == MobileInsightsTab::Tokens,
                        move || active_tab.set(MobileInsightsTab::Tokens),
                    ))
                    .child(seg_button(
                        "Effort",
                        tab == MobileInsightsTab::Effort,
                        move || active_tab.set(MobileInsightsTab::Effort),
                    )),
            );

            let Some(dash) = crate::insights::compute_dashboard_for_ui(ui) else {
                return view()
                    .w_full()
                    .gap_3()
                    .child(range_bar)
                    .child(empty_state(
                        Icon::Insights,
                        Tone::Neutral,
                        "Loading insights",
                        "",
                        None,
                    ))
                    .into_element();
            };

            let tab_body = match tab {
                MobileInsightsTab::Overview => render_overview_tab(&dash),
                MobileInsightsTab::Tokens => render_tokens_tab(state, &dash),
                MobileInsightsTab::Effort => render_effort_tab(ui, &dash),
            };

            view()
                .w_full()
                .gap_3()
                .child(range_bar)
                .child(render_kpi_strip(&dash))
                .child(tab_bar)
                .child(tab_body)
                .into_element()
        })));

    let mut page = nav_page().title("Insights");
    if is_ios() {
        let reconnect = ios_header_reconnect_item(ui, state, None);
        if let Some(item) = reconnect {
            page = page.header_right_items(vec![item]);
        }
    } else {
        page = page.header(mobile_pushed_header(
            ui,
            state,
            None,
            "Settings",
            move || state.pop(),
            mobile_title("Insights").truncate().min_w(px(0.)),
            None,
        ));
    }

    page.child(view().flex_1().min_h(px(0.)).bg(BACKGROUND).child(body))
}
