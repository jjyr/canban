//! Mobile terminal viewport and soft-keyboard input sink for Android and iOS.
//!
//! Works around `nsh_base::Terminal` (NSH `0.7.2`) using a single-line `BlurAndSubmit` hidden
//! `input()` without `on_submit` or `on_key_press`: on Android/iOS soft keyboards, pressing Enter
//! triggers `onEditorAction` / `commitText("\n")` (emitting `on_submit` + blurring the keyboard)
//! instead of a hardware `KeyEvent`, and soft Backspace edits via `deleteSurroundingText`
//! (emitting `on_key_press("Backspace")`).
//!
//! Mounting a `multiline(true)` + `SubmitBehavior::Submit` sink here guarantees:
//! - Soft-keyboard Enter sends `\r` and keeps the keyboard open and focused.
//! - Soft-keyboard Backspace (empty, single-char, or multi-char) sends `\x7f` without leaking
//!   stray deletes during IME preedit composition.
//! - Hardware keyboards continue to deliver Enter, Backspace, Tab, Escape, arrows, and `Ctrl+*`
//!   via `on_key_with(..., for_focus: true)` without double-firing.
use crate::{
    model::StyledCell,
    portable::{ControllerSlot, adaptive_rgba, parse_rgb_or},
    view::FontSpec,
};
use nsh_base::{TerminalColor, TerminalModes, TerminalRun, TerminalSize, TerminalStyle, input};
use nsh_core::{
    element::measure_text,
    prelude::*,
    time::{Instant, now},
};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};

const RESIZE_SETTLE: Duration = Duration::from_millis(80);

/// Deterministic soft-keyboard input state machine for mobile terminals.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MobileTerminalSink {
    sent: String,
    composing: bool,
    pending: Option<String>,
    /// Count of `\x7f` bytes already emitted from `on_key_press("Backspace")` that may be
    /// followed by a corresponding text shrink in `on_change`.
    pending_backspaces: usize,
}

impl MobileTerminalSink {
    /// Handles `on_change(text)` from the hidden mobile `input()` sink.
    pub fn changed(&mut self, text: &str) -> String {
        if self.composing {
            self.pending = Some(text.to_owned());
            return String::new();
        }
        self.commit(text)
    }

    /// Handles `on_composition_change(composing)` from the hidden mobile `input()` sink.
    pub fn composed(&mut self, composing: bool) -> String {
        self.composing = composing;
        if composing {
            self.pending_backspaces = 0;
            return String::new();
        }
        match self.pending.take() {
            Some(text) => self.commit(&text),
            None => String::new(),
        }
    }

    /// Handles `on_submit` from Android `onEditorAction` / `commitText("\n")` and iOS `UITextView`
    /// Return under `SubmitBehavior::Submit`. Flushes any pending composition before `\r`.
    pub fn submitted(&mut self) -> String {
        self.pending_backspaces = 0;
        let mut out = if self.composing {
            self.composing = false;
            self.pending
                .take()
                .map(|text| self.commit(&text))
                .unwrap_or_default()
        } else {
            String::new()
        };
        out.push('\r');
        out
    }

    /// Handles `on_key_press(key)` from soft keyboards (`deleteSurroundingText`, `deleteBackward`).
    /// Enter is intentionally handled via [`Self::submitted`] (or normalized in [`Self::changed`])
    /// to avoid sending `\r\r` when a keyboard reports both `key("Enter")` and `onEditorAction`.
    pub fn key_press(&mut self, key: &str) -> Option<&'static str> {
        if self.composing {
            return None;
        }
        match key {
            "Backspace" => {
                self.pending_backspaces = self.pending_backspaces.saturating_add(1);
                Some("\x7f")
            }
            "Tab" => {
                self.pending_backspaces = 0;
                Some("\t")
            }
            "Escape" => {
                self.pending_backspaces = 0;
                Some("\x1b")
            }
            _ => None,
        }
    }

    fn commit(&mut self, text: &str) -> String {
        let shared_bytes: usize = self
            .sent
            .chars()
            .zip(text.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        let deleted_chars = self.sent[shared_bytes..].chars().count();
        let inserted = &text[shared_bytes..];

        let mut out = String::new();
        if deleted_chars > 0 {
            let extra_backspaces = deleted_chars.saturating_sub(self.pending_backspaces);
            self.pending_backspaces = self.pending_backspaces.saturating_sub(deleted_chars);
            for _ in 0..extra_backspaces {
                out.push('\x7f');
            }
        }
        if !inserted.is_empty() {
            self.pending_backspaces = 0;
            out.push_str(&inserted.replace("\r\n", "\r").replace('\n', "\r"));
        }
        text.clone_into(&mut self.sent);
        out
    }
}

#[derive(Clone, Copy)]
enum KeyBytes {
    Fixed(&'static str),
    Cursor(char),
}

impl KeyBytes {
    fn encode(self, modes: TerminalModes) -> String {
        match self {
            Self::Fixed(s) => s.to_owned(),
            Self::Cursor(c) if modes.application_cursor => format!("\x1bO{c}"),
            Self::Cursor(c) => format!("\x1b[{c}"),
        }
    }
}

const CTRL_BINDINGS: [(&str, &str); 26] = [
    ("ctrl+a", "\x01"),
    ("ctrl+b", "\x02"),
    ("ctrl+c", "\x03"),
    ("ctrl+d", "\x04"),
    ("ctrl+e", "\x05"),
    ("ctrl+f", "\x06"),
    ("ctrl+g", "\x07"),
    ("ctrl+h", "\x08"),
    ("ctrl+i", "\x09"),
    ("ctrl+j", "\x0a"),
    ("ctrl+k", "\x0b"),
    ("ctrl+l", "\x0c"),
    ("ctrl+m", "\x0d"),
    ("ctrl+n", "\x0e"),
    ("ctrl+o", "\x0f"),
    ("ctrl+p", "\x10"),
    ("ctrl+q", "\x11"),
    ("ctrl+r", "\x12"),
    ("ctrl+s", "\x13"),
    ("ctrl+t", "\x14"),
    ("ctrl+u", "\x15"),
    ("ctrl+v", "\x16"),
    ("ctrl+w", "\x17"),
    ("ctrl+x", "\x18"),
    ("ctrl+y", "\x19"),
    ("ctrl+z", "\x1a"),
];

fn hardware_key_bindings() -> Vec<(&'static str, KeyBytes)> {
    use KeyBytes::*;
    let mut out = vec![
        ("enter", Fixed("\r")),
        ("backspace", Fixed("\x7f")),
        ("tab", Fixed("\t")),
        ("shift+tab", Fixed("\x1b[Z")),
        ("escape", Fixed("\x1b")),
        ("up", Cursor('A')),
        ("down", Cursor('B')),
        ("right", Cursor('C')),
        ("left", Cursor('D')),
        ("home", Cursor('H')),
        ("end", Cursor('F')),
        ("delete", Fixed("\x1b[3~")),
        ("pageup", Fixed("\x1b[5~")),
        ("pagedown", Fixed("\x1b[6~")),
        ("alt+left", Fixed("\x1bb")),
        ("alt+right", Fixed("\x1bf")),
        ("alt+backspace", Fixed("\x1b\x7f")),
    ];
    let apple = matches!(
        try_os(),
        Some(nsh_core::platform::Os::MacOs | nsh_core::platform::Os::Ios)
    );
    for (k, bytes) in CTRL_BINDINGS {
        if !apple && k == "ctrl+q" {
            continue;
        }
        out.push((k, Fixed(bytes)));
    }
    if apple {
        out.extend([
            ("cmd+backspace", Fixed("\x15")),
            ("cmd+left", Fixed("\x01")),
            ("cmd+right", Fixed("\x05")),
        ]);
    }
    out
}

fn font_css(family: &str, size: Points) -> String {
    let families = nsh_core::css_font_families(family);
    format!(
        "{}px {}",
        size.0,
        if families.is_empty() {
            "monospace"
        } else {
            &families
        }
    )
}

fn font_family(family: Option<SharedString>) -> SharedString {
    family
        .filter(|f| !f.trim().is_empty())
        .or_else(|| nsh_base::theme().font_mono.clone())
        .unwrap_or_else(|| SharedString::from("monospace"))
}

const ANSI: [u32; 16] = [
    0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666,
    0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
];

fn indexed_hex(n: u8) -> u32 {
    match n {
        0..=15 => ANSI[n as usize],
        16..=231 => {
            let n = n - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v as u32 * 40 };
            level(n / 36) << 16 | level(n / 6 % 6) << 8 | level(n % 6)
        }
        _ => {
            let v = 8 + (n - 232) as u32 * 10;
            v << 16 | v << 8 | v
        }
    }
}

fn terminal_color(c: TerminalColor) -> Hsla {
    let hex = match c {
        TerminalColor::Rgb(r, g, b) => (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
        TerminalColor::Indexed(n) => indexed_hex(n),
    };
    nsh_core::color::rgb(hex).into()
}

fn cell_colors(s: TerminalStyle) -> (Option<AdaptiveColor>, Option<AdaptiveColor>) {
    let (fg, bg) = (
        s.fg.map(|c| AdaptiveColor::from(terminal_color(c))),
        s.bg.map(|c| AdaptiveColor::from(terminal_color(c))),
    );
    if !s.inverse {
        return (fg, bg);
    }
    let th = nsh_base::theme();
    (
        Some(bg.unwrap_or(th.background)),
        Some(fg.unwrap_or(th.foreground)),
    )
}

fn run_view(run: TerminalRun) -> AnyElement {
    let s = run.style;
    let mut el = text(run.text);
    if let (Some(fg), _) = cell_colors(s) {
        el = el.text_color(fg);
    }
    if s.bold {
        el = el.font_weight(FontWeight::BOLD);
    }
    if s.italic {
        el = el.italic();
    }
    if s.underline {
        el = el.underline();
    }
    if s.strikethrough {
        el = el.line_through();
    }
    if s.dim || s.hidden {
        el = el.opacity(if s.hidden { 0.0 } else { 0.6 });
    }
    el.into_element()
}

thread_local! {
    static WIDE_ADVANCES: RefCell<HashMap<(String, String), f32>> = RefCell::new(HashMap::new());
}

fn wide_advance(font: &str, grapheme: &str) -> f32 {
    let key = (font.to_owned(), grapheme.to_owned());
    if let Some(width) = WIDE_ADVANCES.with_borrow(|a| a.get(&key).copied()) {
        return width;
    }
    let width = measure_text(font, grapheme).0;
    WIDE_ADVANCES.with_borrow_mut(|a| {
        if a.len() >= 4096 {
            a.clear();
        }
        a.insert(key, width);
    });
    width
}

struct Segment {
    x: f32,
    spacing: f32,
    runs: Vec<TerminalRun>,
}

fn build_segments(cells: &[StyledCell], cell_w: f32, font: &str) -> Vec<Segment> {
    #[derive(PartialEq, Clone, Copy)]
    enum Kind {
        Narrow,
        Wide(i32),
    }
    let mut out: Vec<(Kind, bool, Segment)> = Vec::new();
    let mut col = 0usize;
    for cell in cells {
        let width = usize::from(cell.width.max(1));
        let kind = if width >= 2 {
            Kind::Wide((wide_advance(font, &cell.text) * 100.0).round() as i32)
        } else {
            Kind::Narrow
        };
        let open = matches!(out.last(), Some((k, closed, _)) if *k == kind && !closed);
        if !open {
            let (x, spacing) = match kind {
                Kind::Narrow => (cell_w * col as f32, 0.0),
                Kind::Wide(adv) => {
                    let spacing = 2.0 * cell_w - adv as f32 / 100.0;
                    (cell_w * col as f32 + spacing / 2.0, spacing)
                }
            };
            out.push((
                kind,
                false,
                Segment {
                    x,
                    spacing,
                    runs: Vec::new(),
                },
            ));
        }
        let (_, closed, segment) = out.last_mut().expect("segment");
        match segment.runs.last_mut() {
            Some(last) if last.style == cell.style => last.text.push_str(&cell.text),
            _ => segment.runs.push(TerminalRun::new(&cell.text, cell.style)),
        }
        *closed = kind != Kind::Narrow && cell.text.ends_with('\u{200D}');
        col += width;
    }
    out.into_iter().map(|(_, _, segment)| segment).collect()
}

fn apply_settled_resize(
    slot: &Rc<RefCell<ControllerSlot>>,
    size_cell: &Rc<Cell<Option<TerminalSize>>>,
    pending_resize: &Rc<Cell<Option<(TerminalSize, Instant)>>>,
    rev: Signal<u64>,
    size: TerminalSize,
) {
    if size_cell.get() == Some(size) {
        return;
    }
    size_cell.set(Some(size));
    slot.borrow_mut().apply_resize(size);
    rev.update(|r| *r += 1);
    let _ = pending_resize;
}

fn schedule_resize_settle(
    slot: Rc<RefCell<ControllerSlot>>,
    size_cell: Rc<Cell<Option<TerminalSize>>>,
    pending_resize: Rc<Cell<Option<(TerminalSize, Instant)>>>,
    rev: Signal<u64>,
    delay: Duration,
) {
    set_timeout(delay, move || {
        let Some((size, at)) = pending_resize.get() else {
            return;
        };
        let left = at.saturating_duration_since(now());
        if left.is_zero() {
            pending_resize.set(None);
            apply_settled_resize(&slot, &size_cell, &pending_resize, rev, size);
        } else {
            schedule_resize_settle(slot, size_cell, pending_resize, rev, left);
        }
    });
}

/// Cohesive reactive handle for a mounted mobile terminal viewport and its hidden soft-keyboard
/// input sink.
///
/// Privately owns the frame revision signal and sink/rows `ElementRef` handles so callers in
/// `portable` drive repaints, keyboard focus, and accessory keys through domain operations
/// rather than threading raw element handles.
#[derive(Clone)]
pub(crate) struct MobileTerminalSurface {
    slot: Rc<RefCell<ControllerSlot>>,
    rev: Signal<u64>,
    sink_ref: ElementRef,
    rows_ref: ElementRef,
    modifiers: crate::mobile_bar::MobileModifiers,
    font_memo: Memo<FontSpec>,
    theme_memo: Memo<Value>,
}

impl MobileTerminalSurface {
    pub(crate) fn new(
        slot: Rc<RefCell<ControllerSlot>>,
        modifiers: crate::mobile_bar::MobileModifiers,
        font_memo: Memo<FontSpec>,
        theme_memo: Memo<Value>,
    ) -> Self {
        Self {
            slot,
            rev: signal(0_u64),
            sink_ref: element_ref(),
            rows_ref: element_ref(),
            modifiers,
            font_memo,
            theme_memo,
        }
    }

    pub(crate) fn flush_frame(&self) {
        self.slot.borrow_mut().flush_mobile_frame();
        self.rev.update(|r| *r += 1);
    }

    pub(crate) fn focus_keyboard(&self) {
        self.sink_ref.focus();
    }

    pub(crate) fn set_keyboard_open(&self, open: bool) {
        if open {
            self.sink_ref.focus();
        } else {
            self.sink_ref.blur();
        }
    }

    pub(crate) fn send_accessory_key(&self, key: crate::mobile_bar::AccessoryKey) {
        let guard = self.slot.borrow();
        if guard.is_input_disabled() {
            return;
        }
        let bytes = crate::mobile_bar::encode_accessory_key(key, guard.terminal_modes());
        guard.send_user_input(
            std::str::from_utf8(bytes).expect("ASCII accessory key"),
            self.modifiers,
        );
        self.rows_ref.scroll_to_end(false);
    }

    pub(crate) fn mount(&self) -> View {
        let slot = self.slot.clone();
        let rev = self.rev;
        let sink_ref = self.sink_ref;
        let rows_ref = self.rows_ref;
        let modifiers = self.modifiers;
        let font_memo = self.font_memo;
        let theme_memo = self.theme_memo;
        let sink_state = Rc::new(RefCell::new(MobileTerminalSink::default()));
        let focused = signal(false);
        let composition = signal(Option::<String>::None);
        let rows_frame = signal(Bounds::<Points>::default());
        let size_cell = Rc::new(Cell::new(Option::<TerminalSize>::None));
        let pending_resize = Rc::new(Cell::new(Option::<(TerminalSize, Instant)>::None));

        let family = move || font_family(font_memo.get().family);
        let font_size = move || Points(font_memo.get().size);
        let line_height = move || Points(font_memo.get().line_height);
        let font_css_memo = computed(move || font_css(&family(), font_size()));
        let cell_width = computed(move || {
            let css = font_css(&family(), font_size());
            measure_text(&css, "0000000000") / 10.0
        });

        // Bind hardware keyboard keys while our mobile sink holds focus (Bluetooth keyboards, emulators).
        {
            let slot_keys = slot.clone();
            effect(move || {
                if !focused.get() {
                    return;
                }
                for (keys, bytes) in hardware_key_bindings() {
                    let slot_k = slot_keys.clone();
                    on_key_with(
                        keys,
                        KeyOptions {
                            when: nsh_core::keymap::When::Always,
                            repeat: true,
                            for_focus: true,
                            ..Default::default()
                        },
                        move |_| {
                            let modes = slot_k.borrow().terminal_modes();
                            let encoded = bytes.encode(modes);
                            slot_k.borrow().send_user_input(&encoded, modifiers);
                        },
                    );
                }
            });
        }

        let count = {
            let slot_c = slot.clone();
            move || {
                rev.get();
                slot_c.borrow().line_count()
            }
        };

        let rows = list(count, {
            let slot_row = slot.clone();
            move |at| {
                let cells = {
                    let slot_l = slot_row.clone();
                    computed(move || {
                        rev.get();
                        slot_l.borrow().row_cells(at.index())
                    })
                };
                let caret_col = {
                    let slot_cur = slot_row.clone();
                    computed(move || {
                        rev.get();
                        slot_cur.borrow().cursor_col_for_row(at.index())
                    })
                };
                let composing_text = computed(move || {
                    caret_col.get()?;
                    composition.get().filter(|t| !t.is_empty())
                });
                let cursor_col = {
                    let slot_cur = slot_row.clone();
                    computed(move || {
                        if composition.with(Option::is_some) {
                            return None;
                        }
                        rev.get();
                        slot_cur.borrow().active_cursor_col_for_row(at.index())
                    })
                };
                let bg_cells = cells;
                view()
                    .h(move || Length::from(line_height()))
                    .justify_center()
                    .child(dynamic(move || {
                        let cw = cell_width.get();
                        let mut col = 0usize;
                        let mut boxes = Vec::new();
                        for cell in bg_cells.get() {
                            let w = usize::from(cell.width.max(1));
                            if let (_, Some(bg)) = cell_colors(cell.style) {
                                boxes.push(
                                    view()
                                        .absolute()
                                        .top_0()
                                        .bottom_0()
                                        .left(Length::from(cw * col as f32))
                                        .w(Length::from(cw * w as f32))
                                        .bg(bg)
                                        .into_element(),
                                );
                            }
                            col += w;
                        }
                        view()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .pointer_events(PointerEvents::None)
                            .children(boxes)
                    }))
                    .child(dynamic(move || {
                        let cw = cell_width.get().0;
                        let css = font_css_memo.get();
                        let row_cells = cells.get();
                        let parts = build_segments(&row_cells, cw, &css);
                        if parts.is_empty() {
                            return text("").select_text().into_element();
                        }
                        view()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .justify_center()
                            .children(
                                parts
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, part)| {
                                        text("")
                                            .select_text()
                                            .when(i > 0, |t| t.continues_text(true))
                                            .absolute()
                                            .left(px(part.x))
                                            .when(part.spacing != 0.0, |t| {
                                                t.letter_spacing(px(part.spacing))
                                            })
                                            .children(
                                                part.runs
                                                    .into_iter()
                                                    .map(run_view)
                                                    .collect::<Vec<_>>(),
                                            )
                                            .into_element()
                                    })
                                    .collect::<Vec<_>>(),
                            )
                            .into_element()
                    }))
                    .child(when(
                        move || composing_text.with(Option::is_some),
                        move || {
                            view()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(move || {
                                    Length::from(
                                        cell_width.get() * caret_col.get().unwrap_or(0) as f32,
                                    )
                                })
                                .justify_center()
                                .bg(move || nsh_base::theme().background)
                                .pointer_events(PointerEvents::None)
                                .child(
                                    text(move || {
                                        SharedString::from(composing_text.get().unwrap_or_default())
                                    })
                                    .underline(),
                                )
                        },
                    ))
                    .child(when(
                        move || cursor_col.get().is_some(),
                        move || {
                            view()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(move || {
                                    Length::from(
                                        cell_width.get() * cursor_col.get().unwrap_or(0) as f32,
                                    )
                                })
                                .w(move || Length::from(cell_width.get()))
                                .pointer_events(PointerEvents::None)
                                .bg(move || {
                                    let cur =
                                        parse_rgb_or(&theme_memo.get()["cursor"], [224, 228, 236]);
                                    adaptive_rgba(cur, 0.45)
                                })
                        },
                    ))
            }
        })
        .alignment(ListAlignment::Bottom)
        .estimated_item_size(Points(font_memo.get_untracked().line_height));

        let sink_place = {
            let slot_p = slot.clone();
            computed(move || {
                rev.get();
                let (col, row, view_rows) = slot_p.borrow().cursor_position();
                let frame = rows_frame.get();
                let lh = line_height();
                let above = (frame.size.height - lh * view_rows as f32).max(Points(0.0));
                point(
                    frame.origin.x + cell_width.get() * col as f32,
                    frame.origin.y + above + lh * row as f32,
                )
            })
        };

        let (slot_change, slot_comp, slot_submit, slot_key, slot_paste) = (
            slot.clone(),
            slot.clone(),
            slot.clone(),
            slot.clone(),
            slot.clone(),
        );
        let (st_change, st_comp, st_submit, st_key) = (
            sink_state.clone(),
            sink_state.clone(),
            sink_state.clone(),
            sink_state,
        );

        let mobile_sink = input()
            .element_ref(&sink_ref)
            .absolute()
            .left(move || Length::from(sink_place.get().x))
            .top(move || Length::from(sink_place.get().y))
            .w(px(1.0))
            .h(move || Length::from(line_height()))
            .pointer_events(PointerEvents::None)
            .p_0()
            .border(px(0.0))
            .bg(AdaptiveColor::TRANSPARENT)
            .text_color(AdaptiveColor::TRANSPARENT)
            .opacity(0.02)
            .caret(false)
            .multiline(true)
            .scrollbar(false)
            .submit_behavior(SubmitBehavior::Submit)
            .auto_correct(false)
            .auto_capitalize(AutoCapitalize::None)
            .paste_behavior(PasteBehavior::Report)
            .value(String::new())
            .label("Terminal")
            .on_change(move |text: &str| {
                let out = st_change.borrow_mut().changed(text);
                if !out.is_empty() {
                    slot_change.borrow().send_user_input(&out, modifiers);
                    rows_ref.scroll_to_end(false);
                }
            })
            .on_composition_change(move |c: &Composition| {
                composition.set(c.composing.then(|| c.text.clone()));
                let out = st_comp.borrow_mut().composed(c.composing);
                if !out.is_empty() {
                    slot_comp.borrow().send_user_input(&out, modifiers);
                    rows_ref.scroll_to_end(false);
                }
            })
            .on_submit(move |_: &str| {
                let out = st_submit.borrow_mut().submitted();
                if !out.is_empty() {
                    slot_submit.borrow().send_user_input(&out, modifiers);
                    rows_ref.scroll_to_end(false);
                }
            })
            .on_key_press(move |key: &str| {
                if let Some(bytes) = st_key.borrow_mut().key_press(key) {
                    slot_key.borrow().send_user_input(bytes, modifiers);
                    rows_ref.scroll_to_end(false);
                }
            })
            .on_paste(move |p: &PasteEvent| {
                slot_paste.borrow().paste_text_to_pty(&p.text);
            })
            .on_focus(move || focused.set(true))
            .on_blur(move || focused.set(false));

        let slot_layout = slot;
        let size_layout = size_cell;
        let pending_layout = pending_resize;
        let press_sink = sink_ref;

        view()
            .size_full()
            .overflow_hidden()
            .font_family(family)
            .text_size(move || Length::from(font_size()))
            .text_color(move || nsh_base::theme().foreground)
            .focusable(false)
            .on_press(move |_: &PressEvent| press_sink.focus())
            .child(
                rows.element_ref(&rows_ref)
                    .selectable(true)
                    .flex_1()
                    .min_h(px(0.0))
                    .on_layout(move |b: &Bounds<Points>| {
                        if rows_frame.get_untracked() != *b {
                            rows_frame.set(*b);
                        }
                        let (cw, lh) = (
                            cell_width.get_untracked(),
                            Points(font_memo.get_untracked().line_height),
                        );
                        if cw.0 <= 0.0 || lh.0 <= 0.0 {
                            return;
                        }
                        let cols =
                            (b.size.width.0 / cw.0).floor().clamp(1.0, u16::MAX as f32) as u16;
                        let rows =
                            (b.size.height.0 / lh.0).floor().clamp(1.0, u16::MAX as f32) as u16;
                        let next = TerminalSize::new(cols, rows);
                        if size_layout.get().is_none() {
                            apply_settled_resize(
                                &slot_layout,
                                &size_layout,
                                &pending_layout,
                                rev,
                                next,
                            );
                        } else if size_layout.get() == Some(next) {
                            pending_layout.set(None);
                        } else {
                            let at = now() + RESIZE_SETTLE;
                            if pending_layout.replace(Some((next, at))).is_none() {
                                schedule_resize_settle(
                                    slot_layout.clone(),
                                    size_layout.clone(),
                                    pending_layout.clone(),
                                    rev,
                                    RESIZE_SETTLE,
                                );
                            }
                        }
                    }),
            )
            .child(mobile_sink)
    }
}
