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
use nsh_core::{Haptic, element::header::HeaderItem, prelude::*};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MobileInsightsTab {
    #[default]
    Overview,
    Tokens,
    Effort,
}

fn range_short_label(range: RangeWindow) -> &'static str {
    match range {
        RangeWindow::Days30 => "30D",
        RangeWindow::Days90 => "90D",
        _ => "14D",
    }
}

fn next_range(range: RangeWindow) -> RangeWindow {
    match range {
        RangeWindow::Days14 => RangeWindow::Days30,
        RangeWindow::Days30 => RangeWindow::Days90,
        _ => RangeWindow::Days14,
    }
}

fn seg_button(label_txt: &'static str, active: bool, on_click: impl Fn() + 'static) -> AnyElement {
    press_target()
        .flex_1()
        .min_h(px(36.))
        .px_2()
        .rounded(px(RADIUS_MD))
        .bg(if active {
            ELEVATED.resolve()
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
    let mut lev_item = KpiItem::new("Leverage", format_leverage(lev));
    if let Some(d) = lev_delta.filter(|d| d.abs() >= 0.05) {
        lev_item = lev_item
            .detail(format_leverage_delta(d))
            .detail_tone(if d > 0.0 {
                Tone::Success
            } else {
                Tone::Attention
            });
    }

    let eff = &dash.task_effort;
    let mut fp_item = KpiItem::new(
        "First-Pass",
        eff.first_pass_rate_pct()
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "—".into()),
    );
    fp_item = match eff.first_pass_rate_pct() {
        Some(p) if p >= 80 => fp_item.tone(Tone::Success),
        Some(_) => fp_item.tone(Tone::Attention),
        None => fp_item.muted_value(),
    };
    if eff.resolved > 0 {
        fp_item = fp_item.detail(format!("{}/{}", eff.first_pass, eff.resolved));
    }

    let tu = &dash.token_usage;
    let cache_ratio = tu.totals.usage().cache_hit_ratio();
    let mut cache_item = KpiItem::new(
        "Cache Hit",
        cache_ratio
            .map(|r| format!("{:.1}%", r * 100.0))
            .unwrap_or_else(|| "—".into()),
    );
    cache_item = if cache_ratio.is_some() {
        cache_item.tone(Tone::Info)
    } else {
        cache_item.muted_value()
    };

    let ctx = &tu.context_totals;
    let mut ctx_item = KpiItem::new(
        "Context ≥80%",
        ctx.near_limit_ratio()
            .map(|r| format!("{:.0}%", r * 100.0))
            .unwrap_or_else(|| "—".into()),
    );
    ctx_item = match ctx.near_limit_ratio() {
        Some(r) if r >= 0.40 => ctx_item.tone(Tone::Danger),
        Some(r) if r >= 0.20 => ctx_item.tone(Tone::Attention),
        Some(_) => ctx_item,
        None => ctx_item.muted_value(),
    };
    if ctx.samples > 0 {
        ctx_item = ctx_item.detail(format!("{}/{}", ctx.near_limit_turns, ctx.samples));
    }

    kpi_grid_2x2([lev_item, fp_item, cache_item, ctx_item])
}

fn format_sparkline_peak(ms: u64) -> String {
    if ms >= 3_600_000 {
        let hours = ms as f64 / 3_600_000.0;
        let s = format!("{hours:.1}");
        format!("{}h", s.trim_end_matches(".0"))
    } else {
        format_duration_compact(ms)
    }
}

fn render_activity_sparkline(dash: &Dashboard) -> Option<View> {
    const BAR_SLOTS: usize = 14;
    const CHART_H: f32 = 64.0;
    const USABLE_H: f32 = 52.0;

    if dash.day_rows.is_empty() {
        return None;
    }

    let bars: Vec<u64> = if dash.day_rows.len() <= BAR_SLOTS {
        dash.day_rows
            .iter()
            .map(|r| r.agent_ms.saturating_add(r.dwell_total_ms()))
            .collect()
    } else {
        let n = dash.day_rows.len();
        (0..BAR_SLOTS)
            .map(|slot| {
                let start = slot * n / BAR_SLOTS;
                let end = ((slot + 1) * n / BAR_SLOTS).max(start + 1).min(n);
                dash.day_rows[start..end].iter().fold(0u64, |acc, r| {
                    acc.saturating_add(r.agent_ms)
                        .saturating_add(r.dwell_total_ms())
                })
            })
            .collect()
    };

    let max_ms = bars.iter().copied().max().unwrap_or(0);
    let total_ms: u64 = bars.iter().copied().fold(0u64, u64::saturating_add);
    let start_label = dash
        .day_rows
        .first()
        .map(|r| r.short_label.clone())
        .unwrap_or_default();
    let end_label = dash
        .day_rows
        .last()
        .map(|r| r.short_label.clone())
        .unwrap_or_default();

    let cols: Vec<AnyElement> = bars
        .into_iter()
        .map(|ms| {
            let bar = if ms == 0 || max_ms == 0 {
                view()
                    .w_full()
                    .h(px(2.))
                    .rounded(px(RADIUS_SM))
                    .bg(BORDER_SUBTLE)
            } else {
                let h = ((ms as f32 / max_ms as f32) * USABLE_H).clamp(4.0, USABLE_H);
                view().w_full().h(px(h)).rounded(px(RADIUS_SM)).bg(ACCENT)
            };
            view()
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .justify_end()
                .child(bar)
                .into_element()
        })
        .collect();

    let peak_label = if max_ms > 0 {
        format!("Peak {}", format_sparkline_peak(max_ms))
    } else {
        "0m".to_owned()
    };

    let mut section = view()
        .w_full()
        .gap_2()
        .child(
            view().px_4().child(section_header(
                "ACTIVITY",
                Some(
                    mobile_footnote(peak_label)
                        .tabular_nums()
                        .flex_shrink_0()
                        .into_element(),
                ),
            )),
        )
        .child(
            view().px_4().child(
                view()
                    .w_full()
                    .h(px(CHART_H))
                    .pt(px(6.))
                    .pb(px(4.))
                    .border_t_1()
                    .border_b_1()
                    .border_color(BORDER_SUBTLE)
                    .flex_row()
                    .items_end()
                    .gap_1()
                    .children(cols),
            ),
        );

    if !start_label.is_empty() || !end_label.is_empty() || total_ms > 0 {
        section = section.child(
            view()
                .px_4()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(mobile_footnote(start_label).tabular_nums())
                .child(mobile_footnote(format_duration_compact(total_ms)).tabular_nums())
                .child(mobile_footnote(end_label).tabular_nums()),
        );
    }

    Some(section)
}

fn render_overview_tab(dash: &Dashboard) -> View {
    let mut out = view().w_full().gap_4();

    if let Some(sparkline) = render_activity_sparkline(dash) {
        out = out.child(sparkline);
    }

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
                view().px_4().child(section_header(
                    "MAIN / SUBAGENT",
                    Some(
                        mobile_footnote(format!("Main {main_pct}% · Sub {sub_pct}%"))
                            .flex_shrink_0()
                            .into_element(),
                    ),
                )),
            )
            .child(
                view().px_4().child(
                    view()
                        .w_full()
                        .h(px(8.))
                        .rounded(px(RADIUS_SM))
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
            .rounded(px(RADIUS))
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
        .child(
            view()
                .w_full()
                .pt_2()
                .pb_8()
                .gap_3()
                .child(dynamic(move || {
                    let tab = active_tab.get();

                    let tab_bar = view().px_4().child(
                        view()
                            .w_full()
                            .p_0p5()
                            .rounded(px(RADIUS))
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
                        .child(render_kpi_strip(&dash))
                        .child(tab_bar)
                        .child(tab_body)
                        .into_element()
                })),
        );

    let mut page = nav_page().title("Insights");
    if is_ios() {
        let mut items = Vec::new();
        items.push(
            HeaderItem::symbol("calendar")
                .key("mobile-insights-range")
                .label(range_short_label(ui.insights.range.get_untracked()))
                .on_press(move || {
                    trigger_haptic(Haptic::Selection);
                    let cur = ui.insights.range.get_untracked();
                    ui.insights.range.set(next_range(cur));
                }),
        );
        if let Some(item) = ios_header_reconnect_item(ui, state, None) {
            items.push(item);
        }
        page = page.header_right_items(items);
    } else {
        let range_trigger = press_target()
            .min_h(px(44.))
            .px_1()
            .items_center()
            .justify_center()
            .active(|s| s.opacity(0.72))
            .accessibility_label(Some(SharedString::from("Switch insights range")))
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                let cur = ui.insights.range.get_untracked();
                ui.insights.range.set(next_range(cur));
            })
            .child(
                view()
                    .px_2p5()
                    .py_1()
                    .rounded(px(RADIUS_SM))
                    .bg(INSET)
                    .child(
                        text(move || range_short_label(ui.insights.range.get()))
                            .tabular_nums()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT),
                    ),
            )
            .into_element();
        page = page.header(mobile_pushed_header(
            ui,
            state,
            None,
            "Settings",
            move || state.pop(),
            mobile_title("Insights").truncate().min_w(px(0.)),
            Some(range_trigger),
        ));
    }

    page.child(view().flex_1().min_h(px(0.)).bg(BACKGROUND).child(body))
}
