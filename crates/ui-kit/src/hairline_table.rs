//! Flat hairline table with 1px horizontal dividers and zero outer box borders.
use super::{muted, tokens::*};
use nsh_core::prelude::*;

pub struct HairlineTable {
    columns: Vec<(SharedString, Option<f32>, bool)>,
    rows: Vec<Vec<AnyElement>>,
}

impl HairlineTable {
    pub fn new() -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    /// Add a flexible (flex-1) column.
    pub fn column(mut self, title: impl Into<SharedString>) -> Self {
        self.columns.push((title.into(), None, false));
        self
    }

    /// Add a fixed-width column; `align_right` right-aligns numeric/tabular cells.
    pub fn fixed_column(
        mut self,
        title: impl Into<SharedString>,
        width: f32,
        align_right: bool,
    ) -> Self {
        self.columns.push((title.into(), Some(width), align_right));
        self
    }

    pub fn row<I, E>(mut self, cells: I) -> Self
    where
        I: IntoIterator<Item = E>,
        E: IntoElement,
    {
        self.rows
            .push(cells.into_iter().map(IntoElement::into_element).collect());
        self
    }
}

impl Default for HairlineTable {
    fn default() -> Self {
        Self::new()
    }
}

impl IntoElement for HairlineTable {
    fn into_element(self) -> AnyElement {
        let mut header = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .gap(px(SPACE_SM))
            .py(px(SPACE_SM))
            .border_b_1()
            .border_color(BORDER_SUBTLE);
        for (title, width, align_right) in &self.columns {
            let mut cell = view().min_w(px(0.)).flex_row().items_center();
            if let Some(w) = width {
                cell = cell.w(px(*w)).flex_shrink_0();
            } else {
                cell = cell.flex_1();
            }
            if *align_right {
                cell = cell.justify_end();
            }
            cell = cell.child(
                muted(title.clone())
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .truncate(),
            );
            header = header.child(cell);
        }

        let mut table = view().w_full().min_w(px(0.)).flex_col().child(header);
        for row_cells in self.rows {
            let mut row_view = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap(px(SPACE_SM))
                .py(px(SPACE_SM))
                .border_b_1()
                .border_color(BORDER_SUBTLE);
            for (idx, cell_el) in row_cells.into_iter().enumerate() {
                let (width, align_right) = self
                    .columns
                    .get(idx)
                    .map(|(_, w, r)| (*w, *r))
                    .unwrap_or((None, false));
                let mut cell = view().min_w(px(0.)).flex_row().items_center();
                if let Some(w) = width {
                    cell = cell.w(px(w)).flex_shrink_0();
                } else {
                    cell = cell.flex_1();
                }
                if align_right {
                    cell = cell.justify_end();
                }
                row_view = row_view.child(cell.child(cell_el));
            }
            table = table.child(row_view);
        }

        table.into_element()
    }
}

pub fn hairline_table() -> HairlineTable {
    HairlineTable::new()
}
