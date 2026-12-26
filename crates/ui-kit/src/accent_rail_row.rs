//! Locked 2px left semantic accent rail + bottom 1px hairline divider row.
use super::{Tone, tokens::*, tone_colors};
use nsh_core::prelude::*;

pub struct AccentRailRow {
    tone: Tone,
    tinted_bg: bool,
    bottom_border: bool,
    children: Vec<AnyElement>,
    trailing: Option<AnyElement>,
}

impl AccentRailRow {
    pub fn new(tone: Tone) -> Self {
        Self {
            tone,
            tinted_bg: false,
            bottom_border: true,
            children: Vec::new(),
            trailing: None,
        }
    }

    pub fn tinted(mut self) -> Self {
        self.tinted_bg = true;
        self
    }

    pub fn borderless(mut self) -> Self {
        self.bottom_border = false;
        self
    }

    pub fn child(mut self, element: impl IntoElement) -> Self {
        self.children.push(element.into_element());
        self
    }

    pub fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing = Some(element.into_element());
        self
    }
}

impl IntoElement for AccentRailRow {
    fn into_element(self) -> AnyElement {
        let (bg, fg) = tone_colors(self.tone);
        let inner = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_stretch()
            .bg(if self.tinted_bg { bg } else { CLEAR })
            .child(view().w(px(2.)).flex_shrink_0().bg(fg))
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(SPACE_SM))
                    .pl(px(SPACE_MD))
                    .pr(px(SPACE_SM))
                    .py(px(SPACE_SM))
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .flex_col()
                            .gap(px(SPACE_XS))
                            .children(self.children),
                    )
                    .children(self.trailing.map(|t| view().flex_shrink_0().child(t))),
            );
        let mut outer = view().w_full().min_w(px(0.)).child(inner);
        if self.bottom_border {
            outer = outer.border_b_1().border_color(BORDER_SUBTLE);
        }
        outer.into_element()
    }
}

pub fn accent_rail_row(tone: Tone) -> AccentRailRow {
    AccentRailRow::new(tone)
}
