//! Split action button with optional menu trigger and built-in in-place running/progress morph.
use super::{
    Icon, Variant, hint_tooltip, icon_tinted, live_dot, loading_spinner, press_target, tokens::*,
};
use nsh_core::prelude::*;
use std::rc::Rc;

type PressCallback = Box<dyn Fn(&()) + 'static>;
type LabelFn = Rc<dyn Fn() -> SharedString + 'static>;
type BoolOptFn = Rc<dyn Fn() -> Option<bool> + 'static>;

pub struct SplitActionButton {
    label: LabelFn,
    running_label: LabelFn,
    variant: Variant,
    compact: bool,
    height: Option<f32>,
    radius: Option<f32>,
    bg_override: Option<ThemeColor>,
    leading: Option<Icon>,
    icon_color: Option<ThemeColor>,
    running_live_dot: bool,
    running: Box<dyn Fn() -> bool + 'static>,
    disabled: Box<dyn Fn() -> bool + 'static>,
    on_press: PressCallback,
    on_menu: Option<PressCallback>,
    on_cancel: Option<(SharedString, PressCallback)>,
    primary_a11y: Option<SharedString>,
    primary_tooltip: Option<(LabelFn, Placement)>,
    menu_title: SharedString,
    menu_tooltip: Option<(SharedString, Placement)>,
    menu_expanded: Option<BoolOptFn>,
    use_chevron_icon: bool,
}

impl SplitActionButton {
    pub fn new(
        label: impl Into<SharedString>,
        variant: Variant,
        on_press: impl Fn(&()) + 'static,
    ) -> Self {
        let label = label.into();
        let idle_lbl = label.clone();
        let run_lbl = label;
        Self {
            label: Rc::new(move || idle_lbl.clone()),
            running_label: Rc::new(move || run_lbl.clone()),
            variant,
            compact: false,
            height: None,
            radius: None,
            bg_override: None,
            leading: None,
            icon_color: None,
            running_live_dot: false,
            running: Box::new(|| false),
            disabled: Box::new(|| false),
            on_press: Box::new(on_press),
            on_menu: None,
            on_cancel: None,
            primary_a11y: None,
            primary_tooltip: None,
            menu_title: "More options".into(),
            menu_tooltip: None,
            menu_expanded: None,
            use_chevron_icon: false,
        }
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn height(mut self, h: f32) -> Self {
        self.height = Some(h);
        self
    }

    pub fn radius(mut self, r: f32) -> Self {
        self.radius = Some(r);
        self
    }

    pub fn bg(mut self, color: ThemeColor) -> Self {
        self.bg_override = Some(color);
        self
    }

    pub fn icon(mut self, kind: Icon) -> Self {
        self.leading = Some(kind);
        self
    }

    pub fn icon_color(mut self, color: ThemeColor) -> Self {
        self.icon_color = Some(color);
        self
    }

    pub fn dynamic_label(mut self, label: impl Fn() -> SharedString + 'static) -> Self {
        self.label = Rc::new(label);
        self
    }

    pub fn running(
        mut self,
        running_label: impl Into<SharedString>,
        is_running: impl Fn() -> bool + 'static,
    ) -> Self {
        let lbl = running_label.into();
        self.running_label = Rc::new(move || lbl.clone());
        self.running = Box::new(is_running);
        self
    }

    pub fn dynamic_running(
        mut self,
        running_label: impl Fn() -> SharedString + 'static,
        is_running: impl Fn() -> bool + 'static,
    ) -> Self {
        self.running_label = Rc::new(running_label);
        self.running = Box::new(is_running);
        self
    }

    pub fn running_live_dot(mut self) -> Self {
        self.running_live_dot = true;
        self
    }

    pub fn on_cancel(
        mut self,
        title: impl Into<SharedString>,
        on_cancel: impl Fn(&()) + 'static,
    ) -> Self {
        self.on_cancel = Some((title.into(), Box::new(on_cancel)));
        self
    }

    pub fn disabled(mut self, is_disabled: impl Fn() -> bool + 'static) -> Self {
        self.disabled = Box::new(is_disabled);
        self
    }

    pub fn primary_a11y(mut self, label: impl Into<SharedString>) -> Self {
        self.primary_a11y = Some(label.into());
        self
    }

    pub fn primary_tooltip(
        mut self,
        tip: impl Fn() -> SharedString + 'static,
        placement: Placement,
    ) -> Self {
        self.primary_tooltip = Some((Rc::new(tip), placement));
        self
    }

    pub fn menu(mut self, title: impl Into<SharedString>, on_menu: impl Fn(&()) + 'static) -> Self {
        self.menu_title = title.into();
        self.on_menu = Some(Box::new(on_menu));
        self
    }

    pub fn menu_tooltip(mut self, tip: impl Into<SharedString>, placement: Placement) -> Self {
        self.menu_tooltip = Some((tip.into(), placement));
        self
    }

    pub fn menu_expanded(mut self, expanded: impl Fn() -> Option<bool> + 'static) -> Self {
        self.menu_expanded = Some(Rc::new(expanded));
        self
    }

    pub fn chevron_icon(mut self) -> Self {
        self.use_chevron_icon = true;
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
        let bg = self.bg_override.unwrap_or_else(|| bg_for(variant));
        let h = self
            .height
            .unwrap_or(if self.compact { 26.0 } else { CONTROL_HEIGHT });
        let rad = self
            .radius
            .unwrap_or(if self.compact { RADIUS_MD } else { RADIUS });
        let px_pad = if self.compact { SPACE_SM } else { SPACE_MD };
        let idle_label = self.label;
        let run_label = self.running_label;
        let leading = self.leading;
        let leading_fg = self.icon_color.unwrap_or(fg);
        let use_live_dot = self.running_live_dot;
        let use_chevron = self.use_chevron_icon;
        let text_size = if self.compact { 11.5 } else { CAPTION_SIZE };

        let mut primary_btn = press_target()
            .app_class(super::motion::CONTROL_TRANSITION)
            .h(px(h))
            .px(px(px_pad))
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .bg(move || {
                if use_live_dot && is_running.get() {
                    SELECTED
                } else {
                    bg
                }
            })
            .hover(move |s| {
                if matches!(variant, Variant::Primary) {
                    s.opacity(0.9)
                } else {
                    s.bg(CARD_HOVER)
                }
            })
            .active(|s| s.opacity(0.7))
            .disabled(move || is_running.get() || is_disabled.get())
            .disabled_style(move |s| {
                s.opacity(if is_running.get() {
                    if use_live_dot { 1.0 } else { 0.85 }
                } else {
                    0.45
                })
            })
            .child(dynamic(move || {
                if is_running.get() {
                    if use_live_dot {
                        Some(live_dot(ACCENT).into_element())
                    } else {
                        Some(loading_spinner(12.0, fg).into_element())
                    }
                } else {
                    leading.map(|k| {
                        icon_tinted(k, leading_fg)
                            .w(px(12.))
                            .h(px(12.))
                            .into_element()
                    })
                }
            }))
            .child(
                text(move || -> SharedString {
                    if is_running.get() {
                        (run_label)()
                    } else {
                        (idle_label)()
                    }
                })
                .text_size(px(text_size))
                .font_weight(FontWeight::MEDIUM)
                .tabular_nums()
                .text_color(move || {
                    if use_live_dot && is_running.get() {
                        ACCENT
                    } else {
                        fg
                    }
                }),
            )
            .on_press(self.on_press);

        if let Some(a11y) = self.primary_a11y {
            primary_btn = primary_btn.accessibility_label(a11y);
        }

        let primary_el: AnyElement = if let Some((tip_fn, placement)) = self.primary_tooltip {
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip(move || (tip_fn)()).placement(placement))
                .child(primary_btn)
                .into_element()
        } else {
            primary_btn.into_element()
        };

        let mut group = view()
            .self_start()
            .flex_shrink_0()
            .flex_row()
            .items_center()
            .overflow_hidden()
            .rounded(px(rad))
            .bg(move || {
                if use_live_dot && is_running.get() {
                    SELECTED
                } else {
                    bg
                }
            })
            .border_1()
            .border_color(move || {
                if use_live_dot && is_running.get() {
                    BORDER_SUBTLE
                } else if matches!(variant, Variant::Primary | Variant::Quiet) {
                    CLEAR
                } else {
                    BORDER
                }
            })
            .child(primary_el);

        let on_menu = self.on_menu.map(Rc::new);
        let on_cancel = self.on_cancel.map(|(t, cb)| (t, Rc::new(cb)));
        if on_menu.is_some() || on_cancel.is_some() {
            let menu_title = self.menu_title;
            let menu_tooltip = self.menu_tooltip;
            let menu_expanded = self.menu_expanded;
            let divider_color = if matches!(variant, Variant::Primary) {
                ON_ACCENT
            } else {
                BORDER
            };
            let right_w = if self.compact { 22.0 } else { 28.0 };

            let trailing = dynamic(move || {
                if is_running.get()
                    && let Some((ref cancel_title, ref cancel_cb)) = on_cancel
                {
                    let cb = cancel_cb.clone();
                    let title = cancel_title.clone();
                    return press_target()
                        .app_class(super::motion::CONTROL_TRANSITION)
                        .h(px(h))
                        .px_1p5()
                        .items_center()
                        .justify_center()
                        .bg(if use_live_dot { SELECTED } else { bg })
                        .border_l_1()
                        .border_color(BORDER_SUBTLE)
                        .hover(|s| s.bg(CARD_HOVER))
                        .active(|s| s.opacity(0.7))
                        .accessibility_label(move || Some(title.clone()))
                        .child(icon_tinted(Icon::Close, MUTED).w(px(11.)).h(px(11.)))
                        .on_press(move |e: &()| (cb)(e))
                        .into_element();
                }

                let Some(ref menu_cb) = on_menu else {
                    return view().into_element();
                };
                let cb = menu_cb.clone();
                let title = menu_title.clone();
                let mut menu_btn = press_target()
                    .app_class(super::motion::CONTROL_TRANSITION)
                    .h(px(h))
                    .w(px(right_w))
                    .items_center()
                    .justify_center()
                    .bg(bg)
                    .hover(move |s| {
                        if matches!(variant, Variant::Primary) {
                            s.opacity(0.9)
                        } else {
                            s.bg(CARD_HOVER)
                        }
                    })
                    .active(|s| s.opacity(0.7))
                    .disabled(move || is_running.get() || is_disabled.get())
                    .disabled_style(|s| s.opacity(0.45))
                    .has_popup(true)
                    .accessibility_label(move || Some(title.clone()))
                    .on_press(move |e: &()| (cb)(e));

                if let Some(ref exp_fn) = menu_expanded {
                    let exp = exp_fn.clone();
                    menu_btn = menu_btn.expanded(move || (exp)());
                }

                if use_chevron {
                    menu_btn = menu_btn.child(
                        icon_tinted(
                            Icon::ChevronDown,
                            if matches!(variant, Variant::Primary) {
                                ON_ACCENT
                            } else {
                                MUTED
                            },
                        )
                        .w(px(11.))
                        .h(px(11.)),
                    );
                } else {
                    menu_btn = menu_btn.child(text("▾").text_size(px(10.0)).text_color(fg));
                }

                let divider = if matches!(variant, Variant::Primary) {
                    view()
                        .w(px(1.))
                        .h(px((h - 10.).max(12.)))
                        .bg(ON_ACCENT)
                        .opacity(0.25)
                        .flex_shrink_0()
                        .into_element()
                } else {
                    view()
                        .w(px(1.))
                        .h(px(h))
                        .bg(divider_color)
                        .flex_shrink_0()
                        .into_element()
                };

                let menu_el: AnyElement = if let Some((ref tip, placement)) = menu_tooltip {
                    let tip = tip.clone();
                    view()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip(tip).placement(placement))
                        .child(menu_btn)
                        .into_element()
                } else {
                    menu_btn.into_element()
                };

                view()
                    .flex_row()
                    .items_center()
                    .flex_shrink_0()
                    .child(divider)
                    .child(menu_el)
                    .into_element()
            });

            group = group.child(trailing);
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
