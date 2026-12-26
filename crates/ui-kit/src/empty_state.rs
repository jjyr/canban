//! Quiet, flat, borderless empty state with optional icon and single action.
use super::{Icon, icon_tinted, muted, tokens::*};
use nsh_core::prelude::*;

pub struct EmptyState {
    label: SharedString,
    icon: Option<Icon>,
    action: Option<AnyElement>,
}

impl EmptyState {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            action: None,
        }
    }

    pub fn icon(mut self, kind: Icon) -> Self {
        self.icon = Some(kind);
        self
    }

    pub fn action(mut self, element: impl IntoElement) -> Self {
        self.action = Some(element.into_element());
        self
    }
}

impl IntoElement for EmptyState {
    fn into_element(self) -> AnyElement {
        let mut container = view()
            .w_full()
            .min_w(px(0.))
            .py(px(SPACE_LG))
            .px(px(SPACE_MD))
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(SPACE_SM));
        if let Some(kind) = self.icon {
            container = container.child(icon_tinted(kind, MUTED).w(px(18.)).h(px(18.)));
        }
        container = container.child(muted(self.label));
        if let Some(act) = self.action {
            container = container.child(act);
        }
        container.into_element()
    }
}

pub fn empty_state(label: impl Into<SharedString>) -> EmptyState {
    EmptyState::new(label)
}
