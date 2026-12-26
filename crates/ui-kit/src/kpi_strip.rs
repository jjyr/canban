//! Flat horizontal KPI strip separated by 1px hairline vertical dividers.
use super::{Tone, muted, tokens::*, tone_colors};
use nsh_core::prelude::*;

pub struct KpiItem {
    pub label: SharedString,
    pub value: SharedString,
    pub detail: Option<SharedString>,
    pub tone: Tone,
}

impl KpiItem {
    pub fn new(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            detail: None,
            tone: Tone::Neutral,
        }
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }
}

pub fn kpi_strip(items: impl IntoIterator<Item = KpiItem>) -> View {
    let items: Vec<KpiItem> = items.into_iter().collect();
    let mut row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_stretch()
        .border_b_1()
        .border_color(BORDER_SUBTLE);

    for (idx, item) in items.into_iter().enumerate() {
        let value_color = match item.tone {
            Tone::Neutral => TEXT,
            other => tone_colors(other).1,
        };
        let mut cell = view()
            .flex_1()
            .min_w(px(0.))
            .flex_col()
            .gap(px(SPACE_XS))
            .py(px(SPACE_MD))
            .px(px(SPACE_MD));
        if idx > 0 {
            cell = cell.border_l_1().border_color(BORDER_SUBTLE);
        }
        let mut value_row = view().flex_row().items_baseline().gap(px(6.0)).child(
            text(item.value)
                .text_size(px(18.0))
                .font_weight(FontWeight::SEMIBOLD)
                .tabular_nums()
                .text_color(value_color),
        );
        if let Some(detail) = item.detail
            && !detail.is_empty()
        {
            value_row = value_row.child(muted(detail).tabular_nums());
        }
        cell = cell.child(muted(item.label).truncate()).child(value_row);
        row = row.child(cell);
    }

    row
}
