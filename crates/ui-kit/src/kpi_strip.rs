//! Flat horizontal KPI strip and 2x2 grid separated by 1px hairline dividers.
use super::{Tone, hint_tooltip, muted, tokens::*, tone_colors};
use nsh_core::prelude::*;

pub struct KpiItem {
    pub label: SharedString,
    pub value: SharedString,
    pub detail: Option<SharedString>,
    pub detail_tone: Option<Tone>,
    pub tone: Tone,
    pub muted_value: bool,
    pub mono: bool,
    pub tooltip: Option<SharedString>,
}

impl KpiItem {
    pub fn new(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            detail: None,
            detail_tone: None,
            tone: Tone::Neutral,
            muted_value: false,
            mono: false,
            tooltip: None,
        }
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn detail_tone(mut self, tone: Tone) -> Self {
        self.detail_tone = Some(tone);
        self
    }

    pub fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    pub fn muted_value(mut self) -> Self {
        self.muted_value = true;
        self
    }

    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    pub fn tooltip(mut self, tip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }
}

fn render_kpi_cell(item: KpiItem, left_divider: bool) -> View {
    let value_color = if item.muted_value {
        MUTED
    } else {
        match item.tone {
            Tone::Neutral => TEXT,
            other => tone_colors(other).1,
        }
    };
    let mut val_text = text(item.value)
        .text_size(px(16.0))
        .font_weight(FontWeight::BOLD)
        .tabular_nums()
        .text_color(value_color);
    if item.mono {
        val_text = val_text.font_family(MONO_FONT);
    }

    let mut value_row = view()
        .flex_row()
        .items_baseline()
        .gap(px(6.0))
        .child(val_text);
    if let Some(detail) = item.detail
        && !detail.is_empty()
    {
        let detail_color = match item.detail_tone {
            Some(Tone::Neutral) | None => MUTED,
            Some(other) => tone_colors(other).1,
        };
        let mut detail_text = text(detail)
            .text_size(px(11.5))
            .tabular_nums()
            .text_color(detail_color);
        if item.mono {
            detail_text = detail_text.font_family(MONO_FONT);
        }
        value_row = value_row.child(detail_text);
    }

    let mut cell = view()
        .flex_1()
        .min_w(px(0.))
        .flex_col()
        .gap(px(SPACE_XS))
        .py(px(SPACE_SM))
        .px(px(SPACE_MD))
        .child(
            muted(item.label)
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .truncate(),
        )
        .child(value_row);
    if left_divider {
        cell = cell.border_l_1().border_color(BORDER_SUBTLE);
    }
    if let Some(tip) = item.tooltip
        && !tip.is_empty()
    {
        cell = cell.tooltip(hint_tooltip(tip));
    }
    cell
}

pub fn kpi_strip(items: impl IntoIterator<Item = KpiItem>) -> View {
    let items: Vec<KpiItem> = items.into_iter().collect();
    let mut row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_stretch()
        .border_t_1()
        .border_b_1()
        .border_color(BORDER_SUBTLE);

    for (idx, item) in items.into_iter().enumerate() {
        row = row.child(render_kpi_cell(item, idx > 0));
    }

    row
}

pub fn kpi_grid_2x2(items: impl IntoIterator<Item = KpiItem>) -> View {
    let mut iter = items.into_iter();
    let mut rows: Vec<Vec<KpiItem>> = Vec::new();
    while let Some(first) = iter.next() {
        let mut pair = vec![first];
        if let Some(second) = iter.next() {
            pair.push(second);
        }
        rows.push(pair);
    }
    let row_count = rows.len();
    let mut grid = view()
        .w_full()
        .min_w(px(0.))
        .flex_col()
        .border_t_1()
        .border_b_1()
        .border_color(BORDER_SUBTLE);
    for (row_idx, pair) in rows.into_iter().enumerate() {
        let mut row = view().w_full().min_w(px(0.)).flex_row().items_stretch();
        if row_idx + 1 < row_count {
            row = row.border_b_1().border_color(BORDER_SUBTLE);
        }
        for (col_idx, item) in pair.into_iter().enumerate() {
            row = row.child(render_kpi_cell(item, col_idx > 0));
        }
        grid = grid.child(row);
    }
    grid
}
