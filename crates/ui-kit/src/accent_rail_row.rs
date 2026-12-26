//! Locked 2px left semantic accent rail + bottom 1px hairline divider row.
use super::{Tone, tokens::*, tone_colors};
use nsh_core::prelude::*;

pub struct AccentRailRow {
    tone: Tone,
    rail_color: Option<ThemeColor>,
    bg: Option<ThemeColor>,
    tinted_bg: bool,
    top_border: bool,
    bottom_border: bool,
    border_color: ThemeColor,
    opacity: Option<f32>,
    padding_x: Option<f32>,
    padding_y: Option<f32>,
    children: Vec<AnyElement>,
    trailing: Option<AnyElement>,
}

impl AccentRailRow {
    pub fn new(tone: Tone) -> Self {
        Self {
            tone,
            rail_color: None,
            bg: None,
            tinted_bg: false,
            top_border: false,
            bottom_border: true,
            border_color: BORDER_SUBTLE,
            opacity: None,
            padding_x: None,
            padding_y: None,
            children: Vec::new(),
            trailing: None,
        }
    }

    pub fn tinted(mut self) -> Self {
        self.tinted_bg = true;
        self
    }

    pub fn rail_color(mut self, color: ThemeColor) -> Self {
        self.rail_color = Some(color);
        self
    }

    pub fn bg(mut self, color: ThemeColor) -> Self {
        self.bg = Some(color);
        self
    }

    pub fn top_border(mut self) -> Self {
        self.top_border = true;
        self
    }

    pub fn border_color(mut self, color: ThemeColor) -> Self {
        self.border_color = color;
        self
    }

    pub fn borderless(mut self) -> Self {
        self.bottom_border = false;
        self
    }

    pub fn opacity(mut self, opacity: f32) -> Self {
        self.opacity = Some(opacity);
        self
    }

    pub fn padding(mut self, x: f32, y: f32) -> Self {
        self.padding_x = Some(x);
        self.padding_y = Some(y);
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
        let (tone_bg, tone_fg) = tone_colors(self.tone);
        let rail = self.rail_color.unwrap_or(tone_fg);
        let bg = self
            .bg
            .unwrap_or(if self.tinted_bg { tone_bg } else { CLEAR });
        let pl = self.padding_x.unwrap_or(SPACE_MD);
        let pr = self.padding_x.unwrap_or(SPACE_SM);
        let py = self.padding_y.unwrap_or(SPACE_SM);
        let inner = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_stretch()
            .bg(bg)
            .child(view().w(px(2.)).flex_shrink_0().bg(rail))
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(SPACE_SM))
                    .pl(px(pl))
                    .pr(px(pr))
                    .py(px(py))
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
        if self.top_border {
            outer = outer.border_t_1();
        }
        if self.bottom_border {
            outer = outer.border_b_1();
        }
        if self.top_border || self.bottom_border {
            outer = outer.border_color(self.border_color);
        }
        if let Some(op) = self.opacity {
            outer = outer.opacity(op);
        }
        outer.into_element()
    }
}

pub fn accent_rail_row(tone: Tone) -> AccentRailRow {
    AccentRailRow::new(tone)
}
