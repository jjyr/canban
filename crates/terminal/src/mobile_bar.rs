//! Mobile terminal accessory key bar, sticky `Ctrl` encoding, and pinch-zoom scaling helpers.
use nsh_base::TerminalModes;
use nsh_core::{Haptic, element::ImageSrc, platform::Os, prelude::*};
use std::rc::Rc;

#[derive(Clone, Copy)]
pub struct MobileModifiers {
    pub(crate) ctrl: Signal<bool>,
    pub(crate) shift: Signal<bool>,
}

impl Default for MobileModifiers {
    fn default() -> Self {
        Self {
            ctrl: signal(false),
            shift: signal(false),
        }
    }
}

/// Encode a one-shot Shift chord using the active terminal keyboard protocol.
pub fn shifted_input(model: &mut crate::model::Model, data: &str, ctrl: bool) -> Vec<u8> {
    use crate::ffi::*;
    let key = match data {
        "\r" => GHOSTTY_KEY_ENTER,
        "\t" => GHOSTTY_KEY_TAB,
        "\x1b" => GHOSTTY_KEY_ESCAPE,
        "\x7f" => GHOSTTY_KEY_BACKSPACE,
        "\x1b[D" | "\x1bOD" => GHOSTTY_KEY_ARROW_LEFT,
        "\x1b[C" | "\x1bOC" => GHOSTTY_KEY_ARROW_RIGHT,
        "\x1b[A" | "\x1bOA" => GHOSTTY_KEY_ARROW_UP,
        "\x1b[B" | "\x1bOB" => GHOSTTY_KEY_ARROW_DOWN,
        _ => {
            if ctrl && let Some(bytes) = apply_sticky_ctrl(data) {
                return bytes;
            }
            let mut bytes = data.as_bytes().to_vec();
            if let Some(first) = bytes.first_mut() {
                first.make_ascii_uppercase();
            }
            return bytes;
        }
    };
    let mods = GHOSTTY_MODS_SHIFT | if ctrl { GHOSTTY_MODS_CTRL } else { 0 };
    model.key(key, mods as GhosttyMods, None)
}

/// Minimum and maximum font size (in points) allowed by pinch-to-zoom on mobile terminals.
pub const MIN_TERMINAL_FONT_PT: f32 = 9.0;
pub const MAX_TERMINAL_FONT_PT: f32 = 28.0;

/// Hardware/navigation key buttons exposed in the mobile terminal accessory bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessoryKey {
    Esc,
    Tab,
    Enter,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    CtrlC,
}

/// Encodes an [`AccessoryKey`] press into VT/ASCII bytes respecting current [`TerminalModes`].
pub fn encode_accessory_key(key: AccessoryKey, modes: TerminalModes) -> &'static [u8] {
    match key {
        AccessoryKey::Esc => b"\x1b",
        AccessoryKey::Tab => b"\t",
        AccessoryKey::Enter => b"\r",
        AccessoryKey::CtrlC => b"\x03",
        AccessoryKey::ArrowUp => {
            if modes.application_cursor {
                b"\x1bOA"
            } else {
                b"\x1b[A"
            }
        }
        AccessoryKey::ArrowDown => {
            if modes.application_cursor {
                b"\x1bOB"
            } else {
                b"\x1b[B"
            }
        }
        AccessoryKey::ArrowRight => {
            if modes.application_cursor {
                b"\x1bOC"
            } else {
                b"\x1b[C"
            }
        }
        AccessoryKey::ArrowLeft => {
            if modes.application_cursor {
                b"\x1bOD"
            } else {
                b"\x1b[D"
            }
        }
    }
}

/// Applies sticky `Ctrl` modifier to the first byte/char of `input`, preserving any trailing text.
/// Returns `None` when `input` does not begin with a mappable ASCII control character.
pub fn apply_sticky_ctrl(input: &str) -> Option<Vec<u8>> {
    let mut chars = input.chars();
    let ch = chars.next()?;
    let ctrl_byte = match ch {
        'a'..='z' => (ch as u8) - b'a' + 1,
        'A'..='Z' => (ch as u8) - b'A' + 1,
        '@' | ' ' => 0x00,
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '^' => 0x1e,
        '_' => 0x1f,
        '?' => 0x7f,
        _ => return None,
    };
    let rest = chars.as_str().as_bytes();
    let mut out = Vec::with_capacity(1 + rest.len());
    out.push(ctrl_byte);
    out.extend_from_slice(rest);
    Some(out)
}

/// Clamps mobile terminal font size (points) to `[MIN_TERMINAL_FONT_PT, MAX_TERMINAL_FONT_PT]`.
pub fn clamp_terminal_font_size(size: f32) -> f32 {
    if !size.is_finite() {
        return 13.0;
    }
    size.clamp(MIN_TERMINAL_FONT_PT, MAX_TERMINAL_FONT_PT)
}

/// Computes the scaled terminal font size from a pinch delta fraction (e.g. `0.1` -> `+10%`).
pub fn scale_font_size(current: f32, pinch_delta: f32) -> f32 {
    let factor = (1.0 + pinch_delta).clamp(0.5, 2.0);
    clamp_terminal_font_size(current * factor)
}

fn bar_color(hex: u32, alpha: f32) -> AdaptiveColor {
    let a = ((alpha.clamp(0.0, 1.0) * 255.0).round() as u32) & 0xff;
    let packed = (hex << 8) | a;
    let hsla: Hsla = rgba(packed).into();
    AdaptiveColor {
        light: hsla,
        dark: hsla,
    }
}

fn maybe_haptic() {
    if matches!(try_os(), Some(Os::Ios | Os::Android)) {
        haptic(Haptic::Selection);
    }
}

fn accessory_button(
    label_text: &'static str,
    a11y: &'static str,
    read_only: impl Fn() -> bool + Copy + 'static,
    action: impl Fn() + 'static,
) -> View {
    view()
        .focusable(false)
        .cursor_pointer()
        .h(px(36.))
        .min_w(px(38.))
        .px(px(11.))
        .rounded(px(8.))
        .items_center()
        .justify_center()
        .border_1()
        .border_color(bar_color(0xffffff, 0.16))
        .bg(bar_color(0x2c2f38, 0.94))
        .active(|s| s.opacity(0.65))
        .opacity(move || if read_only() { 0.4_f32 } else { 1.0_f32 })
        .label(a11y)
        .child(
            text(label_text)
                .text_size(px(13.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(bar_color(0xf0f2f7, 1.0)),
        )
        .on_press(move |_: &PressEvent| {
            if read_only() {
                return;
            }
            maybe_haptic();
            action();
        })
}

fn modifier_button(
    name: &'static str,
    label: &'static str,
    active: Signal<bool>,
    read_only: impl Fn() -> bool + Copy + 'static,
) -> View {
    view()
        .focusable(false)
        .cursor_pointer()
        .h(px(36.))
        .min_w(px(46.))
        .px(px(11.))
        .rounded(px(8.))
        .items_center()
        .justify_center()
        .border_1()
        .border_color(move || {
            if active.get() {
                bar_color(0x4c9eff, 0.95)
            } else {
                bar_color(0xffffff, 0.16)
            }
        })
        .bg(move || {
            if active.get() {
                bar_color(0x2d68c4, 0.95)
            } else {
                bar_color(0x2c2f38, 0.94)
            }
        })
        .active(|s| s.opacity(0.65))
        .opacity(move || if read_only() { 0.4_f32 } else { 1.0_f32 })
        .label(label)
        .child(
            text(name)
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(bar_color(0xf5f7fa, 1.0)),
        )
        .on_press(move |_: &PressEvent| {
            if read_only() {
                return;
            }
            maybe_haptic();
            active.update(|v| *v = !*v);
        })
}

const KEYBOARD_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="4" width="20" height="16" rx="2"/><path d="M6 8h.01M10 8h.01M14 8h.01M18 8h.01M6 12h.01M10 12h.01M14 12h.01M18 12h.01M7 16h10"/></svg>"#;
const CHEVRON_DOWN_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 9 6 6 6-6"/></svg>"#;

/// Renders a docked accessory strip for mobile terminals with a pinned left keyboard toggle
/// (`Show Keyboard` when collapsed / `Hide Keyboard` when open) and a horizontally scrollable
/// key row with one-shot modifiers. Enter stays beside the keyboard toggle.
#[allow(clippy::too_many_arguments)]
pub fn accessory_bar(
    modifiers: MobileModifiers,
    read_only: impl Fn() -> bool + Copy + 'static,
    keyboard_open: impl Fn() -> bool + Copy + 'static,
    on_key: impl Fn(AccessoryKey) + Clone + 'static,
    on_keyboard: impl Fn(bool) + 'static,
    on_paste: impl Fn() + 'static,
    on_fullscreen: Option<Rc<dyn Fn()>>,
) -> View {
    let key_btn = move |label_text: &'static str, a11y: &'static str, key: AccessoryKey| {
        let on_key = on_key.clone();
        accessory_button(label_text, a11y, read_only, move || on_key(key))
    };

    let keyboard_btn = view()
        .focusable(false)
        .cursor_pointer()
        .flex_shrink_0()
        .h(px(36.))
        .w(px(42.))
        .rounded(px(8.))
        .items_center()
        .justify_center()
        .border_1()
        .border_color(move || {
            if keyboard_open() {
                bar_color(0xffffff, 0.16)
            } else {
                bar_color(0xffffff, 0.24)
            }
        })
        .bg(move || {
            if keyboard_open() {
                bar_color(0x2c2f38, 0.94)
            } else {
                bar_color(0x353a47, 0.98)
            }
        })
        .active(|s| s.opacity(0.65))
        .label(move || {
            if keyboard_open() {
                SharedString::from("Hide Keyboard")
            } else {
                SharedString::from("Show Keyboard")
            }
        })
        .child(dynamic(move || {
            let markup = if keyboard_open() {
                CHEVRON_DOWN_SVG
            } else {
                KEYBOARD_SVG
            };
            svg(ImageSrc::svg_markup(markup))
                .w(px(18.))
                .h(px(18.))
                .text_color(bar_color(0xf0f2f7, 1.0))
                .pointer_events(PointerEvents::None)
        }))
        .on_press(move |_: &PressEvent| {
            let open = keyboard_open();
            maybe_haptic();
            on_keyboard(!open);
        });

    let paste_btn = view()
        .focusable(false)
        .cursor_pointer()
        .h(px(36.))
        .px(px(11.))
        .rounded(px(8.))
        .items_center()
        .justify_center()
        .border_1()
        .border_color(bar_color(0xffffff, 0.16))
        .bg(bar_color(0x2c2f38, 0.94))
        .active(|s| s.opacity(0.65))
        .opacity(move || if read_only() { 0.4_f32 } else { 1.0_f32 })
        .label("Paste from clipboard")
        .child(
            text("Paste")
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(bar_color(0xf0f2f7, 1.0)),
        )
        .on_press(move |_: &PressEvent| {
            if read_only() {
                return;
            }
            maybe_haptic();
            on_paste();
        });

    let mut row = view()
        .flex_row()
        .items_center()
        .gap(px(7.))
        .px(px(8.))
        .h_full()
        .child(modifier_button(
            "Shift",
            "Shift modifier",
            modifiers.shift,
            read_only,
        ))
        .child(key_btn("Esc", "Escape", AccessoryKey::Esc))
        .child(key_btn("Tab", "Tab", AccessoryKey::Tab))
        .child(modifier_button(
            "Ctrl",
            "Control modifier",
            modifiers.ctrl,
            read_only,
        ))
        .child(key_btn("↑", "Up Arrow", AccessoryKey::ArrowUp))
        .child(key_btn("↓", "Down Arrow", AccessoryKey::ArrowDown))
        .child(key_btn("←", "Left Arrow", AccessoryKey::ArrowLeft))
        .child(key_btn("→", "Right Arrow", AccessoryKey::ArrowRight))
        .child(key_btn("^C", "Interrupt Ctrl+C", AccessoryKey::CtrlC))
        .child(paste_btn);

    if let Some(toggle) = on_fullscreen {
        row = row.child(
            view()
                .focusable(false)
                .cursor_pointer()
                .h(px(36.))
                .min_w(px(36.))
                .px(px(9.))
                .rounded(px(8.))
                .items_center()
                .justify_center()
                .border_1()
                .border_color(bar_color(0xffffff, 0.16))
                .bg(bar_color(0x2c2f38, 0.94))
                .active(|s| s.opacity(0.65))
                .label("Toggle fullscreen")
                .child(
                    text("⤢")
                        .text_size(px(14.5))
                        .text_color(bar_color(0xf0f2f7, 1.0)),
                )
                .on_press(move |_: &PressEvent| {
                    maybe_haptic();
                    toggle();
                }),
        );
    }

    view()
        .w_full()
        .h(px(48.))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .border_t_1()
        .border_color(bar_color(0xffffff, 0.10))
        .bg(bar_color(0x181a20, 0.98))
        .child(
            view()
                .flex_shrink_0()
                .h_full()
                .pl(px(8.))
                .pr(px(8.))
                .flex_row()
                .items_center()
                .border_r_1()
                .border_color(bar_color(0xffffff, 0.10))
                .gap(px(5.))
                .child(keyboard_btn)
                .child(key_btn("Enter", "Enter", AccessoryKey::Enter)),
        )
        .child(
            scroll()
                .keyboard_taps(KeyboardTaps::Always)
                .horizontal()
                .scrollbar(false)
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .child(row),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accessory_keys_respect_normal_and_application_cursor_modes() {
        let normal = TerminalModes::default();
        assert_eq!(encode_accessory_key(AccessoryKey::Esc, normal), b"\x1b");
        assert_eq!(encode_accessory_key(AccessoryKey::Tab, normal), b"\t");
        assert_eq!(encode_accessory_key(AccessoryKey::CtrlC, normal), b"\x03");
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowUp, normal),
            b"\x1b[A"
        );
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowDown, normal),
            b"\x1b[B"
        );
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowRight, normal),
            b"\x1b[C"
        );
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowLeft, normal),
            b"\x1b[D"
        );

        let mut decckm = TerminalModes::default();
        decckm.application_cursor = true;
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowUp, decckm),
            b"\x1bOA"
        );
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowDown, decckm),
            b"\x1bOB"
        );
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowRight, decckm),
            b"\x1bOC"
        );
        assert_eq!(
            encode_accessory_key(AccessoryKey::ArrowLeft, decckm),
            b"\x1bOD"
        );
    }

    #[test]
    fn sticky_ctrl_transforms_first_character_and_preserves_tail() {
        assert_eq!(apply_sticky_ctrl("c"), Some(vec![0x03]));
        assert_eq!(apply_sticky_ctrl("C"), Some(vec![0x03]));
        assert_eq!(apply_sticky_ctrl("d"), Some(vec![0x04]));
        assert_eq!(apply_sticky_ctrl("z"), Some(vec![0x1a]));
        assert_eq!(apply_sticky_ctrl("[hello"), Some(b"\x1bhello".to_vec()));
        assert_eq!(apply_sticky_ctrl("\\"), Some(vec![0x1c]));
        assert_eq!(apply_sticky_ctrl("]"), Some(vec![0x1d]));
        assert_eq!(apply_sticky_ctrl("@"), Some(vec![0x00]));
        assert_eq!(apply_sticky_ctrl(" "), Some(vec![0x00]));
        assert_eq!(apply_sticky_ctrl("_"), Some(vec![0x1f]));
        assert_eq!(apply_sticky_ctrl("?"), Some(vec![0x7f]));
        assert_eq!(apply_sticky_ctrl(""), None);
        assert_eq!(apply_sticky_ctrl("你"), None);
    }

    #[test]
    fn pinch_font_scaling_clamps_within_mobile_bounds() {
        assert_eq!(scale_font_size(13.0, 0.2), 15.6);
        assert_eq!(scale_font_size(26.0, 0.5), MAX_TERMINAL_FONT_PT);
        assert_eq!(scale_font_size(10.0, -0.5), MIN_TERMINAL_FONT_PT);
        assert_eq!(clamp_terminal_font_size(f32::NAN), 13.0);
    }
}
