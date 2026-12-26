//! Board-only window chrome Project tab strip and persistent Search trigger.
//! No background work or durable acknowledgement.
pub(crate) mod model;
use crate::{presenter::*, quick_open};
use canban_ui_kit::{tokens::*, *};
use model::Summary;
use nsh_core::prelude::*;
use std::collections::BTreeMap;

pub fn strip(ui: Ui, trailing: impl IntoElement) -> impl IntoElement {
    let rows = computed(move || {
        let idx = ui.index.get();
        let hosts = ui.snapshot.with(|s| {
            idx.project_order
                .iter()
                .map(|p| {
                    let hid = s.project_host(&p.id);
                    let label = s.project_host_badge(&p.id);
                    let offline = s.is_host_offline(hid);
                    (p.id.clone(), (label, offline))
                })
                .collect::<BTreeMap<_, _>>()
        });
        ui.reminders.with(|reminders| {
            model::projects_from_reminders_with_hosts(&idx.project_order, reminders, &hosts)
        })
    });
    let has_projects = computed(move || !rows.get().is_empty());

    let container_w = signal(0_f32);
    let trailing_w = signal(0_f32);
    let max_tab_w = computed(move || model::max_tab_width(container_w.get()));
    let visible = computed(move || {
        let all = rows.get();
        let selected = ui.project.get();
        let cw = container_w.get();
        let tw = trailing_w.get();
        let drag_reserve = if ui.narrow.get() { 0. } else { 64. };
        let cap = max_tab_w.get();
        if cw <= 0. {
            return model::VisibleTabs {
                rows: all,
                hidden_count: 0,
                tab_max_w: cap,
            };
        }
        let base = (cw - tw - drag_reserve - model::STRIP_CHROME_OVERHEAD).max(0.);
        let avail_no_badge = (base - model::PICKER_WIDTH_COMPACT).max(0.);
        let avail_with_badge = (base - model::PICKER_WIDTH_OVERFLOW).max(0.);
        model::visible_tabs(&all, &selected, avail_no_badge, avail_with_badge, cap)
    });
    let visible_rows = computed(move || visible.get().rows);
    let hidden_count = computed(move || visible.get().hidden_count);
    let effective_tab_max_w = computed(move || visible.get().tab_max_w);
    let last_id = computed(move || visible_rows.get().last().map(|r| r.id.clone()));

    view()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1()
        .window_drag(true)
        .on_layout(move |b: &Bounds<Points>| {
            let w = b.size.width.0;
            if (container_w.get_untracked() - w).abs() > 0.5 {
                container_w.set(w);
            }
        })
        .child(when(
            move || has_projects.get(),
            move || {
                view()
                    .flex_shrink_0()
                    .h_full()
                    .overflow_hidden()
                    .border_l_1()
                    .border_r_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .gap_0()
                    .child(each(
                        move || visible_rows.get(),
                        |r| r.id.clone(),
                        move |row, _| project_tab(ui, row, effective_tab_max_w, last_id),
                    ))
            },
        ))
        .child(picker_trigger(ui, rows, has_projects, hidden_count))
        .child(
            view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .on_layout(move |b: &Bounds<Points>| {
                    let w = b.size.width.0;
                    if (trailing_w.get_untracked() - w).abs() > 0.5 {
                        trailing_w.set(w);
                    }
                })
                .child(trailing),
        )
        .child(
            view()
                .flex_1()
                .min_w(move || px(if ui.narrow.get() { 0. } else { 64. }))
                .h_full()
                .window_drag(true),
        )
}

fn project_tab(
    ui: Ui,
    row: ReadSignal<Summary>,
    max_tab_w: Memo<f32>,
    last_id: Memo<Option<String>>,
) -> impl IntoElement {
    let id = row.get_untracked().id;
    let id_sel = id.clone();
    let id_last = id.clone();
    let is_selected = computed(move || ui.project.get() == id_sel);
    let is_last = computed(move || last_id.get().as_deref() == Some(id_last.as_str()));
    let tab_w = computed(move || model::tab_width(&row.get()).min(max_tab_w.get()));

    view()
        .relative()
        .h_full()
        .w(move || px(tab_w.get()))
        .flex_shrink_0()
        .window_drag(false)
        .border_r_1()
        .border_color(move || if is_last.get() { CLEAR } else { BORDER })
        .tooltip(
            hint_tooltip(move || SharedString::from(row.get().tooltip()))
                .placement(Placement::Bottom),
        )
        .child(dynamic(move || {
            let selected = is_selected.get();
            view()
                .relative()
                .w_full()
                .h_full()
                .px_1()
                .flex_row()
                .items_center()
                .child(
                    canban_ui_kit::press_target()
                        .w_full()
                        .h(px(28.))
                        .rounded(px(RADIUS_MD))
                        .min_w(px(0.))
                        .overflow_hidden()
                        .px_2()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .role(Some(AccessibilityRole::Tab))
                        .selected(selected)
                        .bg(if selected { SELECTED } else { CLEAR })
                        .hover(move |s| s.bg(if selected { SELECTED } else { INSET }))
                        .focus(|s| s.ring(px(1.)).ring_color(ACCENT))
                        .accessibility_label(move || {
                            let r = row.get();
                            let name = r.display_name();
                            let mut label_text = if r.attention == 0 {
                                format!("Project · {name}")
                            } else {
                                format!("Project · {name} · Cards with updates: {}", r.attention)
                            };
                            if selected {
                                label_text.push_str(" · Current");
                            }
                            Some(label_text.into())
                        })
                        .child(
                            icon_tinted(Icon::Folder, if selected { ACCENT } else { MUTED })
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(
                            label(move || row.get().display_name())
                                .text_size(px(12.5))
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(move || {
                                    if selected || row.get().attention > 0 {
                                        TEXT.resolve()
                                    } else {
                                        MUTED.resolve()
                                    }
                                })
                                .min_w(px(0.))
                                .flex_1()
                                .truncate(),
                        )
                        .child(when(
                            move || row.get().attention > 0,
                            move || {
                                view().flex_shrink_0().child(reminder_count(
                                    move || row.get().attention,
                                    move || row.get().pending,
                                ))
                            },
                        ))
                        .on_press(move |_: &()| {
                            let pid = row.get_untracked().id;
                            if ui.project.get_untracked() != pid
                                || ui.page.get_untracked() != "board"
                                || !ui.card.get_untracked().is_empty()
                            {
                                quick_open::switch_project(ui, &pid);
                            }
                        }),
                )
        }))
}

fn picker_trigger(
    ui: Ui,
    rows: Memo<Vec<Summary>>,
    has_projects: Memo<bool>,
    hidden_count: Memo<usize>,
) -> impl IntoElement {
    view()
        .flex_shrink_0()
        .window_drag(false)
        .tooltip(
            hint_tooltip(move || {
                let n = rows.get().len();
                if n == 0 {
                    SharedString::from("Switch or create Project")
                } else {
                    SharedString::from(format!("Switch or search Projects ({n})"))
                }
            })
            .placement(Placement::Bottom),
        )
        .child(dynamic(move || {
            if has_projects.get() {
                let hidden = hidden_count.get();
                let mut btn = canban_ui_kit::press_target()
                    .h(px(30.))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .rounded(px(RADIUS_SM))
                    .bg(CLEAR)
                    .hover(|s| s.bg(INSET))
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .accessibility_label(move || {
                        if hidden > 0 {
                            Some(format!("Switch Project · {hidden} more").into())
                        } else {
                            Some("Switch Project".into())
                        }
                    })
                    .on_press(move |_: &()| ui.show_search(true));
                if hidden > 0 {
                    btn = btn
                        .px_1p5()
                        .gap_1()
                        .child(
                            label(format!("+{hidden}"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED),
                        )
                        .child(icon(Icon::ChevronDown).w(px(13.)).h(px(13.)));
                } else {
                    btn = btn
                        .w(px(30.))
                        .child(icon(Icon::ChevronDown).w(px(14.)).h(px(14.)));
                }
                btn.into_element()
            } else {
                canban_ui_kit::press_target()
                    .h(px(28.))
                    .px_2()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .rounded(px(RADIUS))
                    .border_1()
                    .border_color(CLEAR)
                    .hover(|s| s.bg(INSET))
                    .focus(|s| s.border_color(ACCENT))
                    .accessibility_label(|| Some("Switch Project · Choose Project".into()))
                    .child(
                        label("Choose Project")
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(13.)),
                    )
                    .child(
                        icon(Icon::ChevronDown)
                            .w(px(13.))
                            .h(px(13.))
                            .flex_shrink_0(),
                    )
                    .on_press(move |_: &()| ui.show_search(true))
                    .into_element()
            }
        }))
}
