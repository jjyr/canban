//! Shared composer primitives unifying Bot, Conversation, and Task inputs across Desktop and Mobile.
//!
//! Enforces:
//! - Floating rounded input card container (`rounded(px(10.))`, `SURFACE`, focus `ACCENT` border).
//! - Uniform icon-only action buttons (`ArrowUp` for Send/Queue, `Stop` for cancel, `Zap` for Steer).
//! - Top-placed shortcut tooltips attached to outer wrapper views so disabled buttons remain inspectable.
//! - 4-layer NSH Flex anti-overflow Queue Bar (`w_full + min_w(0) + overflow_hidden` outer,
//!   `flex_1 + min_w(0) + overflow_hidden` left text container, `flex_shrink_0` prefix,
//!   `flex_1 + min_w(0) + truncate` preview, `flex_shrink_0` trailing action buttons).
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::markdown::MarkdownInput;
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

pub const STOP_TOOLTIP: &str = "Stop";
pub const EDIT_QUEUE_TOOLTIP: &str = "Edit (↑)";
pub const REMOVE_QUEUE_TOOLTIP: &str = "Remove";
pub const REMOVE_QUEUE_A11Y: &str = "Remove queued message";

/// Collapse multi-line or extra whitespace into a single-line preview string.
pub fn normalize_queue_preview(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cap normalized queue preview tooltip text at 400 characters with a trailing ellipsis.
pub fn bounded_queue_tooltip_preview(normalized: &str) -> String {
    if normalized.chars().count() > 400 {
        let mut out: String = normalized.chars().take(399).collect();
        out.push('…');
        out
    } else {
        normalized.to_owned()
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn send_tooltip(note_mode: bool) -> String {
    let label = if note_mode { "Add Note" } else { "Send" };
    format!(
        "{label} (Enter / {} · Shift+Enter for newline)",
        crate::commands::shortcuts::SUBMIT_DISPLAY
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn queue_tooltip() -> String {
    format!(
        "Queue (Enter / {} · Shift+Enter for newline)",
        crate::commands::shortcuts::SUBMIT_DISPLAY
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn steer_tooltip() -> String {
    format!("Steer now ({})", crate::commands::shortcuts::STEER_DISPLAY)
}

/// Shared Desktop floating rounded composer card with focus highlight and click-to-focus.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_composer_card(editor: MarkdownInput) -> View {
    view()
        .w_full()
        .min_w(px(0.))
        .rounded(px(12.))
        .bg(SURFACE)
        .border_1()
        .border_color(move || if editor.focused.get() { ACCENT } else { BORDER })
        .shadow_sm()
        .overflow_hidden()
        .on_press_down(move || {
            if !editor.focused.get_untracked() && !editor.held.get_untracked() {
                editor.focus();
            }
        })
}

/// Desktop `28×28` circular Send (`Icon::ArrowUp`) icon button with top shortcut tooltip.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_send_button(
    note_mode: bool,
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn(&()) + 'static,
) -> View {
    let tip = if note_mode {
        "Add Note (Enter)"
    } else {
        "Send (Enter)"
    };
    let a11y = send_tooltip(note_mode);
    let is_disabled = std::rc::Rc::new(disabled);
    let bg_disabled = is_disabled.clone();
    let icon_disabled = is_disabled.clone();
    view()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Top))
        .child(
            press_target()
                .app_class(motion::CONTROL_TRANSITION)
                .w(px(28.))
                .h(px(28.))
                .rounded_full()
                .items_center()
                .justify_center()
                .bg(move || if bg_disabled() { INSET } else { ACCENT_FILL })
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.6))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(a11y)
                .disabled(move || is_disabled())
                .on_press(on_press)
                .child(dynamic(move || {
                    if icon_disabled() {
                        icon_tinted(Icon::ArrowUp, MUTED)
                            .w(px(15.))
                            .h(px(15.))
                            .opacity(0.6)
                            .into_element()
                    } else {
                        icon_tinted(Icon::ArrowUp, ON_ACCENT)
                            .w(px(15.))
                            .h(px(15.))
                            .into_element()
                    }
                })),
        )
}

/// Desktop `28×28` circular secondary outlined Queue (`Icon::ArrowUp`) icon button shown while streaming.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_queue_button(
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn(&()) + 'static,
) -> View {
    let tip = "Queue (Enter)";
    let a11y = queue_tooltip();
    view()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Top))
        .child(
            press_target()
                .app_class(motion::CONTROL_TRANSITION)
                .w(px(28.))
                .h(px(28.))
                .rounded_full()
                .items_center()
                .justify_center()
                .bg(INSET)
                .border_1()
                .border_color(BORDER)
                .hover(|s| s.bg(SELECTED))
                .active(|s| s.opacity(0.6))
                .disabled_style(|s| s.opacity(0.4))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(a11y)
                .disabled(disabled)
                .on_press(on_press)
                .child(icon_tinted(Icon::ArrowUp, TEXT).w(px(15.)).h(px(15.))),
        )
}

/// Desktop `28×28` circular danger Stop (`Icon::Stop`) icon button shown while streaming.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_stop_button(
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn(&()) + 'static,
) -> View {
    view()
        .flex_shrink_0()
        .tooltip(hint_tooltip(STOP_TOOLTIP).placement(Placement::Top))
        .child(
            press_target()
                .app_class(motion::CONTROL_TRANSITION)
                .w(px(28.))
                .h(px(28.))
                .rounded_full()
                .items_center()
                .justify_center()
                .bg(DANGER_FILL)
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.6))
                .disabled_style(|s| s.opacity(0.4))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(STOP_TOOLTIP)
                .disabled(disabled)
                .on_press(on_press)
                .child(icon_tinted(Icon::Stop, ON_ACCENT).w(px(13.)).h(px(13.))),
        )
}

/// Desktop docked full-bleed anti-overflow Queue Bar with icon-only `Steer (⚡)`, `Edit`, and `Remove` actions.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_queue_bar(
    count: usize,
    full_preview: String,
    steer_disabled: impl Fn() -> bool + 'static,
    on_steer: impl Fn(&()) + 'static,
    on_edit: impl Fn(&()) + 'static,
    on_remove: impl Fn(&()) + 'static,
) -> View {
    let normalized = normalize_queue_preview(&full_preview);
    let quoted_preview = format!("\"{normalized}\"");
    let tooltip_preview = bounded_queue_tooltip_preview(&normalized);
    let tooltip_disabled = tooltip_preview.trim().is_empty();
    let steer_tip = steer_tooltip();
    let steer_a11y = steer_tip.clone();

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .px_3()
        .py_1p5()
        .bg(INSET)
        .border_b_1()
        .border_color(BORDER_SUBTLE)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .tooltip(
                    hint_tooltip(tooltip_preview)
                        .placement(Placement::Top)
                        .max_w(px(420.))
                        .disabled(tooltip_disabled),
                )
                .child(
                    label(format!("Queued ({count}):"))
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ACCENT)
                        .flex_shrink_0(),
                )
                .child(
                    muted(quoted_preview)
                        .text_size(px(12.))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                )
                .children((count > 1).then(|| {
                    view()
                        .px_1p5()
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(SELECTED)
                        .flex_shrink_0()
                        .child(
                            muted(format!("+{}", count - 1))
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .tabular_nums(),
                        )
                })),
        )
        .child(
            view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    view()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip(steer_tip).placement(Placement::Top))
                        .child(
                            press_target()
                                .app_class(motion::CONTROL_TRANSITION)
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(6.))
                                .items_center()
                                .justify_center()
                                .bg(SELECTED)
                                .hover(|s| s.opacity(0.9))
                                .active(|s| s.opacity(0.6))
                                .disabled_style(|s| s.opacity(0.4))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label(steer_a11y)
                                .disabled(steer_disabled)
                                .on_press(on_steer)
                                .child(icon_tinted(Icon::Zap, ACCENT).w(px(13.)).h(px(13.))),
                        ),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip(EDIT_QUEUE_TOOLTIP).placement(Placement::Top))
                        .child(
                            press_target()
                                .app_class(motion::CONTROL_TRANSITION)
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(5.))
                                .items_center()
                                .justify_center()
                                .bg(CLEAR)
                                .hover(|s| s.bg(SELECTED))
                                .active(|s| s.opacity(0.6))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label(EDIT_QUEUE_TOOLTIP)
                                .on_press(on_edit)
                                .child(icon_tinted(Icon::Edit, MUTED).w(px(13.)).h(px(13.))),
                        ),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip(REMOVE_QUEUE_TOOLTIP).placement(Placement::Top))
                        .child(
                            press_target()
                                .app_class(motion::CONTROL_TRANSITION)
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(5.))
                                .items_center()
                                .justify_center()
                                .bg(CLEAR)
                                .hover(|s| s.bg(SELECTED))
                                .active(|s| s.opacity(0.6))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label(REMOVE_QUEUE_A11Y)
                                .on_press(on_remove)
                                .child(icon_tinted(Icon::Close, MUTED).w(px(13.)).h(px(13.))),
                        ),
                ),
        )
}

/// Mobile `44×44` circular primary Send (`Icon::ArrowUp`) button.
pub fn mobile_send_button(
    a11y_label: &'static str,
    can_send: impl Fn() -> bool + Copy + 'static,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    press_target()
        .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
        .w(px(44.))
        .h(px(44.))
        .rounded_full()
        .bg(move || {
            if can_send() {
                ACCENT_FILL.resolve()
            } else {
                BORDER.resolve()
            }
        })
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .active(|s| s.opacity(0.72).scale(0.94))
        .disabled(move || !can_send())
        .accessibility_label(Some(SharedString::from(a11y_label)))
        .child(
            icon_tinted(Icon::ArrowUp, ON_ACCENT)
                .w(px(18.))
                .h(px(18.))
                .opacity(move || if can_send() { 1.0_f32 } else { 0.45_f32 }),
        )
        .on_press(on_press)
}

/// Mobile `44×44` circular secondary outlined Queue (`Icon::ArrowUp`) button shown while streaming.
pub fn mobile_queue_button(
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    press_target()
        .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
        .w(px(44.))
        .h(px(44.))
        .rounded_full()
        .bg(SURFACE)
        .border_1()
        .border_color(BORDER)
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .active(|s| s.opacity(0.72).scale(0.94))
        .disabled(disabled)
        .disabled_style(|s| s.opacity(0.4))
        .accessibility_label(Some(SharedString::from("Queue")))
        .child(icon_tinted(Icon::ArrowUp, TEXT).w(px(18.)).h(px(18.)))
        .on_press(on_press)
}

/// Mobile `44×44` circular danger Stop (`Icon::Stop`) button shown while streaming.
pub fn mobile_stop_button(on_press: impl Fn(&()) + 'static) -> nsh_base::ButtonElement {
    press_target()
        .app_class(motion::CONTROL_TRANSITION)
        .w(px(44.))
        .h(px(44.))
        .rounded_full()
        .bg(DANGER_FILL)
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .active(|s| s.opacity(0.72).scale(0.94))
        .disabled_style(|s| s.opacity(0.4))
        .accessibility_label(Some(SharedString::from(STOP_TOOLTIP)))
        .child(icon_tinted(Icon::Stop, ON_ACCENT).w(px(16.)).h(px(16.)))
        .on_press(on_press)
}

/// Mobile anti-overflow Queue Bar with `36×36` icon-only `Steer (⚡)` and `Remove (×)` buttons.
pub fn mobile_queue_bar(
    prefix_pill: impl IntoElement,
    preview: String,
    steer_disabled: impl Fn() -> bool + 'static,
    on_steer: impl Fn(&()) + 'static,
    on_remove: impl Fn(&()) + 'static,
) -> View {
    let display_preview = normalize_queue_preview(&preview);
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .px_3()
        .py_2()
        .border_t_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(view().flex_shrink_0().child(prefix_pill))
                .child(
                    text(display_preview)
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .text_color(TEXT)
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        )
        .child(
            view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    press_target()
                        .app_class(motion::CONTROL_TRANSITION)
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .rounded(px(8.))
                        .bg(ACCENT_FILL)
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.72).scale(0.94))
                        .disabled(steer_disabled)
                        .disabled_style(|s| s.opacity(0.4))
                        .accessibility_label(Some(SharedString::from("Steer now")))
                        .child(icon_tinted(Icon::Zap, ON_ACCENT).w(px(16.)).h(px(16.)))
                        .on_press(on_steer),
                )
                .child(
                    press_target()
                        .app_class(motion::CONTROL_TRANSITION)
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .rounded(px(8.))
                        .bg(CLEAR)
                        .items_center()
                        .justify_center()
                        .active(|s| s.bg(INSET).opacity(0.72))
                        .accessibility_label(Some(SharedString::from(REMOVE_QUEUE_A11Y)))
                        .child(icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)))
                        .on_press(on_remove),
                ),
        )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn composer_tooltips_include_platform_shortcuts() {
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                send_tooltip(false),
                "Send (Enter / ⌘Enter · Shift+Enter for newline)"
            );
            assert_eq!(
                send_tooltip(true),
                "Add Note (Enter / ⌘Enter · Shift+Enter for newline)"
            );
            assert_eq!(
                queue_tooltip(),
                "Queue (Enter / ⌘Enter · Shift+Enter for newline)"
            );
            assert_eq!(steer_tooltip(), "Steer now (⇧⌘Enter)");
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(
                send_tooltip(false),
                "Send (Enter / Ctrl+Enter · Shift+Enter for newline)"
            );
            assert_eq!(
                send_tooltip(true),
                "Add Note (Enter / Ctrl+Enter · Shift+Enter for newline)"
            );
            assert_eq!(
                queue_tooltip(),
                "Queue (Enter / Ctrl+Enter · Shift+Enter for newline)"
            );
            assert_eq!(steer_tooltip(), "Steer now (Ctrl+Shift+Enter)");
        }
        assert_eq!(STOP_TOOLTIP, "Stop");
        assert_eq!(EDIT_QUEUE_TOOLTIP, "Edit (↑)");
        assert_eq!(REMOVE_QUEUE_TOOLTIP, "Remove");

        let exact_400 = "a".repeat(400);
        assert_eq!(bounded_queue_tooltip_preview(&exact_400), exact_400);
        let over_400 = "b".repeat(401);
        let bounded = bounded_queue_tooltip_preview(&over_400);
        assert_eq!(bounded.chars().count(), 400);
        assert!(bounded.ends_with('…'));
    }
}
