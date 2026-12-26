//! Type-safe mutual-exclusion disclosure state and flat hairline drawer container.
use super::{Icon, chrome_button, label, tokens::*};
use nsh_core::prelude::*;

/// Type-safe mutual-exclusion disclosure state: at most one `K` drawer is open at a time.
#[derive(Clone, Copy)]
pub struct DisclosureState<K: PartialEq + Clone + 'static> {
    active: Signal<Option<K>>,
}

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

    pub fn is_open(&self, key: &K) -> bool {
        self.active.with(|cur| cur.as_ref() == Some(key))
    }

    pub fn open(&self, key: K) {
        self.active.set(Some(key));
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
    header_actions: Vec<AnyElement>,
    on_close: Option<PressCallback>,
    children: Vec<AnyElement>,
}

impl DisclosureDrawer {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            header_actions: Vec::new(),
            on_close: None,
            children: Vec::new(),
        }
    }

    pub fn action(mut self, element: impl IntoElement) -> Self {
        self.header_actions.push(element.into_element());
        self
    }

    pub fn on_close(mut self, on_close: impl Fn(&()) + 'static) -> Self {
        self.on_close = Some(Box::new(on_close));
        self
    }

    pub fn child(mut self, element: impl IntoElement) -> Self {
        self.children.push(element.into_element());
        self
    }
}

impl IntoElement for DisclosureDrawer {
    fn into_element(self) -> AnyElement {
        let mut right = view()
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .gap(px(SPACE_XS))
            .children(self.header_actions);
        if let Some(on_close) = self.on_close {
            right = right.child(chrome_button(Icon::Close, "Close", on_close));
        }
        view()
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
                    .child(
                        label(self.title)
                            .text_size(px(CAPTION_SIZE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .min_w(px(0.))
                            .flex_1(),
                    )
                    .child(right),
            )
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_col()
                    .px(px(SPACE_MD))
                    .py(px(SPACE_SM))
                    .gap(px(SPACE_SM))
                    .children(self.children),
            )
            .into_element()
    }
}

pub fn disclosure_drawer(title: impl Into<SharedString>) -> DisclosureDrawer {
    DisclosureDrawer::new(title)
}
