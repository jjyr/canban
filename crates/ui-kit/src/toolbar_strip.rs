//! Flat horizontal toolbar strip with 1px hairline bottom divider and optional trailing chrome inset.
use super::tokens::*;
use nsh_core::prelude::*;

pub struct ToolbarStrip {
    height: Option<f32>,
    bg: ThemeColor,
    bottom_border: bool,
    padding_x: f32,
    padding_y: f32,
    trailing_inset: Option<f32>,
    left: Vec<AnyElement>,
    right: Vec<AnyElement>,
}

impl ToolbarStrip {
    pub fn new() -> Self {
        Self {
            height: None,
            bg: CLEAR,
            bottom_border: true,
            padding_x: SPACE_MD,
            padding_y: SPACE_SM,
            trailing_inset: None,
            left: Vec::new(),
            right: Vec::new(),
        }
    }

    pub fn height(mut self, height: f32) -> Self {
        self.height = Some(height);
        self
    }

    pub fn bg(mut self, color: ThemeColor) -> Self {
        self.bg = color;
        self
    }

    pub fn borderless(mut self) -> Self {
        self.bottom_border = false;
        self
    }

    pub fn padding_x(mut self, x: f32) -> Self {
        self.padding_x = x;
        self
    }

    pub fn padding_y(mut self, y: f32) -> Self {
        self.padding_y = y;
        self
    }

    /// Reserve explicit trailing space (e.g., for desktop window controls).
    pub fn trailing_inset(mut self, inset: f32) -> Self {
        self.trailing_inset = Some(inset);
        self
    }

    pub fn left(mut self, element: impl IntoElement) -> Self {
        self.left.push(element.into_element());
        self
    }

    pub fn right(mut self, element: impl IntoElement) -> Self {
        self.right.push(element.into_element());
        self
    }
}

impl Default for ToolbarStrip {
    fn default() -> Self {
        Self::new()
    }
}

impl IntoElement for ToolbarStrip {
    fn into_element(self) -> AnyElement {
        let mut bar = view()
            .w_full()
            .min_w(px(0.))
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(SPACE_SM))
            .pl(px(self.padding_x))
            .pr(px(self.trailing_inset.unwrap_or(self.padding_x)))
            .py(px(self.padding_y))
            .bg(self.bg);
        if let Some(h) = self.height {
            bar = bar.h(px(h));
        }
        if self.bottom_border {
            bar = bar.border_b_1().border_color(BORDER_SUBTLE);
        }
        let left_group = view()
            .flex_1()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .gap(px(SPACE_SM))
            .children(self.left);
        bar = bar.child(left_group);
        if !self.right.is_empty() {
            let right_group = view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap(px(SPACE_XS))
                .children(self.right);
            bar = bar.child(right_group);
        }
        bar.into_element()
    }
}

pub fn toolbar_strip() -> ToolbarStrip {
    ToolbarStrip::new()
}
