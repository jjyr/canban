//! Type-safe mutual-exclusion disclosure state and flat hairline drawer container.
use super::{Icon, Tone, chrome_button, label, tokens::*, tone_colors};
use nsh_core::prelude::*;

/// Type-safe mutual-exclusion disclosure state: at most one `K` drawer is open at a time.
pub struct DisclosureState<K: PartialEq + Clone + 'static> {
    active: Signal<Option<K>>,
}

impl<K: PartialEq + Clone + 'static> Clone for DisclosureState<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: PartialEq + Clone + 'static> Copy for DisclosureState<K> {}

impl<K: PartialEq + Clone + 'static> DisclosureState<K> {
    pub fn new() -> Self {
        Self {
            active: signal(None),
        }
    }

    pub fn with_initial(initial: Option<K>) -> Self {
        Self {
            active: signal(initial),
        }
    }

    pub fn active(&self) -> Option<K> {
        self.active.get()
    }

    pub fn active_untracked(&self) -> Option<K> {
        self.active.get_untracked()
    }

    pub fn is_open(&self, key: &K) -> bool {
        self.active.with(|cur| cur.as_ref() == Some(key))
    }

    pub fn open(&self, key: K) {
        self.active.set(Some(key));
    }

    pub fn close_if(&self, key: &K) {
        if self.active.with_untracked(|cur| cur.as_ref() == Some(key)) {
            let _ = self.active.try_set(None);
        }
    }

    pub fn toggle(&self, key: K) {
        let same = self.active.with_untracked(|cur| cur.as_ref() == Some(&key));
        if same {
            self.active.set(None);
        } else {
            self.active.set(Some(key));
        }
    }

    pub fn close(&self) {
        self.active.set(None);
    }

    pub fn signal(&self) -> Signal<Option<K>> {
        self.active
    }
}

impl<K: PartialEq + Clone + 'static> Default for DisclosureState<K> {
    fn default() -> Self {
        Self::new()
    }
}

type PressCallback = Box<dyn Fn(&()) + 'static>;

/// Flat hairline drawer container (no outer bordered box; uses top/bottom 1px hairlines).
pub struct DisclosureDrawer {
    title: SharedString,
    title_tone: Tone,
    header_meta: Vec<AnyElement>,
    header_actions: Vec<AnyElement>,
    on_close: Option<PressCallback>,
    body_bg: Option<ThemeColor>,
    body_flush: bool,
    children: Vec<AnyElement>,
}

impl DisclosureDrawer {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            title_tone: Tone::Neutral,
            header_meta: Vec::new(),
            header_actions: Vec::new(),
            on_close: None,
            body_bg: None,
            body_flush: false,
            children: Vec::new(),
        }
    }

    pub fn title_tone(mut self, tone: Tone) -> Self {
        self.title_tone = tone;
        self
    }

    pub fn header_meta(mut self, element: impl IntoElement) -> Self {
        self.header_meta.push(element.into_element());
        self
    }

    pub fn action(mut self, element: impl IntoElement) -> Self {
        self.header_actions.push(element.into_element());
        self
    }

    pub fn on_close(mut self, on_close: impl Fn(&()) + 'static) -> Self {
        self.on_close = Some(Box::new(on_close));
        self
    }

    pub fn body_bg(mut self, bg: ThemeColor) -> Self {
        self.body_bg = Some(bg);
        self
    }

    pub fn body_flush(mut self) -> Self {
        self.body_flush = true;
        self
    }

    pub fn child(mut self, element: impl IntoElement) -> Self {
        self.children.push(element.into_element());
        self
    }
}

impl IntoElement for DisclosureDrawer {
    fn into_element(self) -> AnyElement {
        let title_color = match self.title_tone {
            Tone::Neutral => TEXT,
            other => tone_colors(other).1,
        };
        let mut right = view()
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .gap(px(SPACE_XS))
            .children(self.header_actions);
        if let Some(on_close) = self.on_close {
            right = right.child(chrome_button(Icon::Close, "Close", on_close));
        }
        let header_left = view()
            .flex_1()
            .min_w(px(0.))
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(SPACE_SM))
            .child(
                label(self.title)
                    .text_size(px(CAPTION_SIZE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(title_color)
                    .tabular_nums()
                    .truncate(),
            )
            .children(self.header_meta);

        let mut body = view().w_full().min_w(px(0.)).flex_col();
        if let Some(bg) = self.body_bg {
            body = body.bg(bg);
        }
        if !self.body_flush {
            body = body.px(px(SPACE_MD)).py(px(SPACE_SM)).gap(px(SPACE_SM));
        }
        body = body.children(self.children);

        let enter = super::motion::enter();
        view()
            .bind_opacity(&enter)
            .w_full()
            .min_w(px(0.))
            .flex_col()
            .bg(INSET)
            .border_t_1()
            .border_b_1()
            .border_color(BORDER_SUBTLE)
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .px(px(SPACE_MD))
                    .py(px(SPACE_SM))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(SPACE_SM))
                    .border_b_1()
                    .border_color(BORDER_SUBTLE)
                    .child(header_left)
                    .child(right),
            )
            .child(body)
            .into_element()
    }
}

pub fn disclosure_drawer(title: impl Into<SharedString>) -> DisclosureDrawer {
    DisclosureDrawer::new(title)
}
