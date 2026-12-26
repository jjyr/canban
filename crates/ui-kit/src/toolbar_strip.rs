//! Flat horizontal toolbar strip with 1px hairline bottom divider and optional trailing chrome inset.
use super::tokens::*;
use nsh_core::prelude::*;

pub struct ToolbarStrip {
    height: Option<f32>,
    bg: ThemeColor,
    top_border: bool,
    bottom_border: bool,
    border_color: ThemeColor,
    wrap: bool,
    clip: bool,
    padding_x: f32,
    padding_y: f32,
    gap: f32,
    left_gap: f32,
    right_gap: f32,
    trailing_inset: Option<f32>,
    left: Vec<AnyElement>,
    right: Vec<AnyElement>,
}

impl ToolbarStrip {
    pub fn new() -> Self {
        Self {
            height: None,
            bg: CLEAR,
            top_border: false,
            bottom_border: true,
            border_color: BORDER_SUBTLE,
            wrap: false,
            clip: false,
            padding_x: SPACE_MD,
            padding_y: SPACE_SM,
            gap: SPACE_SM,
            left_gap: SPACE_SM,
            right_gap: SPACE_XS,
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

    pub fn wrap(mut self) -> Self {
        self.wrap = true;
        self
    }

    pub fn clip(mut self) -> Self {
        self.clip = true;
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

    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }

    pub fn left_gap(mut self, gap: f32) -> Self {
        self.left_gap = gap;
        self
    }

    pub fn right_gap(mut self, gap: f32) -> Self {
        self.right_gap = gap;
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
            .gap(px(self.gap))
            .pl(px(self.padding_x))
            .pr(px(self.trailing_inset.unwrap_or(self.padding_x)))
            .py(px(self.padding_y))
            .bg(self.bg);
        if self.wrap {
            bar = bar.flex_wrap();
        }
        if self.clip {
            bar = bar.overflow_hidden();
        }
        if let Some(h) = self.height {
            bar = bar.h(px(h));
        }
        if self.top_border {
            bar = bar.border_t_1();
        }
        if self.bottom_border {
            bar = bar.border_b_1();
        }
        if self.top_border || self.bottom_border {
            bar = bar.border_color(self.border_color);
        }
        let mut left_group = view()
            .flex_1()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .gap(px(self.left_gap));
        if self.wrap {
            left_group = left_group.flex_wrap();
        }
        if self.clip {
            left_group = left_group.overflow_hidden();
        }
        left_group = left_group.children(self.left);
        bar = bar.child(left_group);
        if !self.right.is_empty() {
            let mut right_group = view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap(px(self.right_gap));
            if self.wrap {
                right_group = right_group.flex_wrap();
            }
            right_group = right_group.children(self.right);
            bar = bar.child(right_group);
        }
        bar.into_element()
    }
}

pub fn toolbar_strip() -> ToolbarStrip {
    ToolbarStrip::new()
}
