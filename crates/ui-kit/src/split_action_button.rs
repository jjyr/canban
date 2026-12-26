//! Split action button with optional menu trigger and built-in in-place running/progress morph.
use super::{Icon, Variant, icon_tinted, loading_spinner, press_target, tokens::*};
use nsh_core::prelude::*;

type PressCallback = Box<dyn Fn(&()) + 'static>;

pub struct SplitActionButton {
    label: SharedString,
    running_label: SharedString,
    variant: Variant,
    compact: bool,
    leading: Option<Icon>,
    running: Box<dyn Fn() -> bool + 'static>,
    disabled: Box<dyn Fn() -> bool + 'static>,
    on_press: PressCallback,
    on_menu: Option<PressCallback>,
    menu_title: SharedString,
}

impl SplitActionButton {
    pub fn new(
        label: impl Into<SharedString>,
        variant: Variant,
        on_press: impl Fn(&()) + 'static,
    ) -> Self {
        let label = label.into();
        Self {
            running_label: label.clone(),
            label,
            variant,
            compact: false,
            leading: None,
            running: Box::new(|| false),
            disabled: Box::new(|| false),
            on_press: Box::new(on_press),
            on_menu: None,
            menu_title: "More options".into(),
        }
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn icon(mut self, kind: Icon) -> Self {
        self.leading = Some(kind);
        self
    }

    pub fn running(
        mut self,
        running_label: impl Into<SharedString>,
        is_running: impl Fn() -> bool + 'static,
    ) -> Self {
        self.running_label = running_label.into();
        self.running = Box::new(is_running);
        self
    }

    pub fn disabled(mut self, is_disabled: impl Fn() -> bool + 'static) -> Self {
        self.disabled = Box::new(is_disabled);
        self
    }

    pub fn menu(mut self, title: impl Into<SharedString>, on_menu: impl Fn(&()) + 'static) -> Self {
        self.menu_title = title.into();
        self.on_menu = Some(Box::new(on_menu));
        self
    }
}

fn fg_for(variant: Variant) -> ThemeColor {
    match variant {
        Variant::Primary => ON_ACCENT,
        Variant::Danger => DANGER,
        Variant::Quiet => MUTED,
        Variant::Secondary => TEXT,
    }
}

fn bg_for(variant: Variant) -> ThemeColor {
    match variant {
        Variant::Primary => ACCENT_FILL,
        Variant::Danger | Variant::Secondary => SURFACE,
        Variant::Quiet => CLEAR,
    }
}

impl IntoElement for SplitActionButton {
    fn into_element(self) -> AnyElement {
        let is_running = computed(self.running);
        let is_disabled = computed(self.disabled);
        let variant = self.variant;
        let fg = fg_for(variant);
        let bg = bg_for(variant);
        let h = if self.compact { 26.0 } else { CONTROL_HEIGHT };
        let rad = if self.compact { RADIUS_MD } else { RADIUS };
        let px_pad = if self.compact { SPACE_SM } else { SPACE_MD };
        let idle_label = self.label;
        let run_label = self.running_label;
        let leading = self.leading;
        let has_menu = self.on_menu.is_some();

        let primary_btn = press_target()
            .app_class(super::motion::CONTROL_TRANSITION)
            .min_h(px(h))
            .px(px(px_pad))
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .bg(bg)
            .hover(move |s| {
                if matches!(variant, Variant::Primary) {
                    s.opacity(0.9)
                } else {
                    s.bg(INSET)
                }
            })
            .active(|s| s.opacity(0.7))
            .disabled(move || is_running.get() || is_disabled.get())
            .disabled_style(move |s| s.opacity(if is_running.get() { 0.85 } else { 0.45 }))
            .child(dynamic(move || {
                if is_running.get() {
                    Some(loading_spinner(12.0, fg).into_element())
                } else {
                    leading.map(|k| icon_tinted(k, fg).w(px(14.)).h(px(14.)).into_element())
                }
            }))
            .child(
                text(move || -> SharedString {
                    if is_running.get() {
                        run_label.clone()
                    } else {
                        idle_label.clone()
                    }
                })
                .text_size(px(CAPTION_SIZE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
            )
            .on_press(self.on_press);

        let mut group = view()
            .self_start()
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .overflow_hidden()
            .rounded(px(rad))
            .bg(bg)
            .border_1()
            .border_color(if matches!(variant, Variant::Primary | Variant::Quiet) {
                CLEAR
            } else {
                BORDER
            })
            .child(primary_btn);

        if let Some(on_menu) = self.on_menu {
            let menu_title = self.menu_title;
            let divider_color = if matches!(variant, Variant::Primary) {
                ON_ACCENT
            } else {
                BORDER
            };
            let menu_btn = press_target()
                .app_class(super::motion::CONTROL_TRANSITION)
                .min_h(px(h))
                .w(px(if self.compact { 24.0 } else { 28.0 }))
                .items_center()
                .justify_center()
                .bg(bg)
                .border_l_1()
                .border_color(divider_color)
                .hover(move |s| {
                    if matches!(variant, Variant::Primary) {
                        s.opacity(0.9)
                    } else {
                        s.bg(INSET)
                    }
                })
                .active(|s| s.opacity(0.7))
                .disabled(move || is_running.get() || is_disabled.get())
                .disabled_style(|s| s.opacity(0.45))
                .accessibility_label(move || Some(menu_title.clone()))
                .child(text("▾").text_size(px(10.0)).text_color(fg))
                .on_press(on_menu);
            group = group.child(menu_btn);
        } else if !has_menu {
            // single button already rounded by outer group
        }

        group.into_element()
    }
}

pub fn split_action_button(
    label: impl Into<SharedString>,
    variant: Variant,
    on_press: impl Fn(&()) + 'static,
) -> SplitActionButton {
    SplitActionButton::new(label, variant, on_press)
}
