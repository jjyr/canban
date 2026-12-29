//! Platform-adaptive mobile chrome helpers: Linear × Editorial hairline typography/spacing tokens,
//! borderless `SURFACE` blocks, native-thread `swipe_row`, native `UITabBar` / `NavigationBar` /
//! `PageSheet` / `Switch` / `AlertDialog`, Undo toast, and haptic helpers.
use super::{MobileSheet, MobileState, mobile_hosts};
use crate::presenter::Ui;
use canban_types::{HostConnectionState, HostSummary};
use canban_ui_kit::{tokens::*, *};
use nsh_base::{alert_dialog, dialog};
use nsh_core::{
    Haptic, HapticImpact, PanActivation, PanDirection,
    element::{PanEvent, Spring, header::HeaderItem},
    mobile::{TabBarItem, tab_bar},
    prelude::*,
};
use std::rc::Rc;

/// Mobile HIG / Material 3 typography & layout tokens.
pub(crate) const MOBILE_HERO_TITLE: f32 = 28.0;
pub(crate) const MOBILE_HEADLINE: f32 = 20.0;
pub(crate) const MOBILE_TITLE: f32 = 17.0;
pub(crate) const MOBILE_BODY: f32 = 16.0;
pub(crate) const MOBILE_SUBHEAD: f32 = 14.5;
pub(crate) const MOBILE_FOOTNOTE: f32 = 13.0;
pub(crate) const MOBILE_SECTION: f32 = 12.5;
pub(crate) const MOBILE_CAPTION: f32 = 12.0;
pub(crate) const MOBILE_CODE: f32 = 12.5;

pub(crate) const MOBILE_RADIUS: f32 = 14.0;
pub(crate) const MOBILE_BTN_H: f32 = 48.0;
pub(crate) const MOBILE_INLINE_BTN_H: f32 = 44.0;

/// Returns `true` when compiled for iOS.
pub(crate) fn is_ios() -> bool {
    cfg!(target_os = "ios")
}

/// Returns `true` on native mobile OS targets (iOS).
pub(crate) fn is_mobile_os() -> bool {
    is_ios()
}

/// Returns `true` on `wasm32` when the WebSocket transport is not currently `Connected`.
pub(crate) fn is_web_offline() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::ws_connection_state()
            != crate::backend_web::WsConnectionState::Connected
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

/// Debounces a text search `Signal<String>` by `delay_ms` milliseconds.
/// Clearing the input to empty flushes immediately at `0ms`, and pending timers are cancelled
/// on subsequent edits and scope cleanup.
pub(crate) fn debounced_search_signal(raw: Signal<String>, delay_ms: u64) -> Signal<String> {
    let debounced = signal(raw.get_untracked());
    let pending_timer: std::rc::Rc<std::cell::RefCell<Option<Spawned<()>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let epoch = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    {
        let pending_timer = std::rc::Rc::clone(&pending_timer);
        let epoch = std::rc::Rc::clone(&epoch);
        cleanup(move || {
            epoch.set(epoch.get().wrapping_add(1));
            if let Some(handle) = pending_timer.borrow_mut().take() {
                handle.cancel();
            }
        });
    }
    effect(move || {
        let next = raw.get();
        if let Some(prev) = pending_timer.borrow_mut().take() {
            prev.cancel();
        }
        let ticket = epoch.get().wrapping_add(1);
        epoch.set(ticket);
        if next.is_empty() || delay_ms == 0 {
            if debounced.get_untracked() != next {
                debounced.set(next);
            }
            return;
        }
        if debounced.get_untracked() == next {
            return;
        }
        let epoch_cb = std::rc::Rc::clone(&epoch);
        let timer_cb = std::rc::Rc::clone(&pending_timer);
        let handle = set_timeout(std::time::Duration::from_millis(delay_ms), move || {
            let _ = timer_cb.borrow_mut().take();
            if epoch_cb.get() == ticket {
                let _ = debounced.try_set(next);
            }
        });
        *pending_timer.borrow_mut() = Some(handle);
    });
    debounced
}

#[derive(Clone, Copy)]
struct WebKeyboardHeight(Signal<f32>);

/// Ensures the Web `visualViewport` keyboard bridge is installed in the current scope
/// without subscribing the caller's reactive tracking scope to keyboard height updates.
/// Uses per-tree context (`provide_context`) so multiple mounted instances (including
/// concurrent DST sessions) stay isolated with zero process-global mutable statics.
pub(crate) fn install_web_keyboard_bridge() {
    if use_context::<WebKeyboardHeight>().is_some() {
        return;
    }
    let sig = signal(0.0_f32);
    provide_context(WebKeyboardHeight(sig));
    on_host_event("canban:viewport:keyboard", move |payload| {
        let open = payload
            .get("open")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let raw_h = payload
            .get("height")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0) as f32;
        let height = if open && raw_h > 0.0 { raw_h } else { 0.0 };
        let _ = sig.try_set(height);
    });
}

/// Effective software keyboard height in logical pixels.
/// Merges `nsh_core::prelude::keyboard_height()` with the host `canban:viewport:keyboard`
/// `visualViewport` bridge so shrinking `#app` above the keyboard still reports open state.
pub(crate) fn effective_keyboard_height() -> f32 {
    let env_kb = keyboard_height().0;
    let host_kb = use_context::<WebKeyboardHeight>()
        .and_then(|ctx| ctx.0.try_get())
        .unwrap_or(0.0);
    env_kb.max(host_kb)
}

/// Total height of the Mobile Web bottom tab bar (`1px` top border + `54px` tab row +
/// full bottom safe-area spacer when the keyboard is closed).
pub fn web_tab_bar_height(safe_bottom: f32, kb_height: f32) -> f32 {
    55.0 + if kb_height > 0.0 {
        0.0
    } else {
        safe_bottom.max(0.0)
    }
}

/// Reactive height of the Mobile Web bottom tab bar for the current viewport.
pub(crate) fn web_tab_bar_height_now() -> f32 {
    web_tab_bar_height(safe_area().bottom.0, effective_keyboard_height())
}

/// Reactive bottom inset for retained Mobile Web tab layers (collapses to `0` when the
/// soft keyboard is open and the tab bar is hidden).
pub(crate) fn web_tab_layer_bottom_inset() -> f32 {
    let kb = effective_keyboard_height();
    if kb > 0.0 {
        0.0
    } else {
        web_tab_bar_height(safe_area().bottom.0, kb)
    }
}

/// Reactive bottom safe-area padding for mobile Chat composers and fallback action bars.
pub(crate) fn composer_bottom_pad() -> f32 {
    if is_mobile_os() {
        keyboard_height().0.max(safe_area().bottom.0).max(8.0)
    } else if effective_keyboard_height() > 0.0 {
        8.0
    } else {
        safe_area().bottom.0.max(10.0)
    }
}

/// Shared non-iOS pushed-page navigation header with collision-free flex layout
/// (`left` back button + `flex-1 min-w-0` truncated title + `shrink-0` right actions
/// including the fixed `44×44` ambient network & sync button and optional `2px` progress hairline).
pub(crate) fn mobile_pushed_header(
    ui: Ui,
    state: MobileState,
    scope_host_id: Option<String>,
    back_label: impl IntoReactive<SharedString>,
    on_back: impl Fn() + 'static,
    center: impl IntoElement,
    trailing: Option<AnyElement>,
) -> View {
    let left_slot = view()
        .min_w(px(88.))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_start()
        .child(
            press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .min_h(px(44.))
                .min_w(px(44.))
                .max_w(px(108.))
                .px_1p5()
                .rounded(px(RADIUS))
                .flex_row()
                .items_center()
                .gap_0p5()
                .overflow_hidden()
                .active(|s| s.opacity(0.82).scale(0.96))
                .accessibility_label(Some(SharedString::from("Back")))
                .child(
                    icon_tinted(Icon::Back, ACCENT)
                        .w(px(16.))
                        .h(px(16.))
                        .flex_shrink_0(),
                )
                .child(
                    text(back_label)
                        .text_size(px(14.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ACCENT)
                        .truncate()
                        .min_w(px(0.)),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    on_back();
                }),
        );

    let right_slot = view()
        .min_w(px(88.))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_end()
        .gap_0p5()
        .child(mobile_header_reconnect_indicator(
            ui,
            state,
            scope_host_id.clone(),
        ))
        .children(trailing);

    view()
        .relative()
        .w_full()
        .h(px(52.))
        .px_2()
        .border_b_1()
        .border_color(BORDER)
        .bg(BACKGROUND)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .child(left_slot)
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .items_center()
                .child(center),
        )
        .child(right_slot)
        .child(mobile_header_progress_hairline(ui, scope_host_id))
}

/// Triggers a native mobile haptic pulse on iOS, or posts a `canban:haptic` bridge message on Web.
pub(crate) fn trigger_haptic(kind: Haptic) {
    if is_mobile_os() {
        haptic(kind);
    } else {
        #[cfg(target_arch = "wasm32")]
        {
            use nsh_core::HapticNotification;
            let style = match kind {
                Haptic::Selection => "selection",
                Haptic::Impact(HapticImpact::Light) => "light",
                Haptic::Impact(HapticImpact::Medium) => "medium",
                Haptic::Impact(HapticImpact::Heavy) => "heavy",
                Haptic::Notification(HapticNotification::Success) => "success",
                Haptic::Notification(HapticNotification::Warning) => "warning",
                Haptic::Notification(HapticNotification::Error) => "error",
                _ => "selection",
            };
            host_post("canban:haptic", serde_json::json!({ "kind": style }));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = kind;
    }
}

/// Bottom scroll padding on root tabs (leaves room for the floating native `TabBar` on iOS).
pub(crate) fn tab_scroll_bottom_pad() -> f32 {
    if is_mobile_os() { 112.0 } else { 28.0 }
}

/// Mobile-safe looping "work in progress" dot whose ping halo stays strictly
/// inside its layout bounds (`scrollWidth == clientWidth`).
pub(crate) fn mobile_live_dot(color: ThemeColor) -> View {
    const BOX: f32 = 16.0;
    const DOT: f32 = 8.0;
    const OFFSET: f32 = (BOX - DOT) / 2.0;
    let dot = || {
        status_dot(color)
            .absolute()
            .top(px(OFFSET))
            .left(px(OFFSET))
    };
    let mark = view()
        .relative()
        .flex_shrink_0()
        .w(px(BOX))
        .h(px(BOX))
        .overflow_hidden()
        .pointer_events(PointerEvents::None);
    if canban_ui_kit::motion::reduced() {
        mark.child(dot())
    } else {
        mark.child(dot().opacity(0.6).animate_ping()).child(dot())
    }
}

fn modal_scrim() -> AdaptiveColor {
    AdaptiveColor {
        light: Hsla::from(rgba(0x0000_0057)),
        dark: Hsla::from(rgba(0x0000_008F)),
    }
}

/// Unified borderless mobile Mermaid diagram block shared by Chat markdown and Card body views.
/// Renders a `44px` hairline header (`Source`/`Diagram`, icon-only `Copy`, icon-only `Expand`)
/// and taps through to `MobileSheet::ImagePreview`, silently falling back to `mobile_code_block`.
pub(crate) fn mobile_mermaid_block(ui: Ui, state: MobileState, code: String) -> View {
    if ui.render_mermaid_cached(&code, current_theme()).is_none() {
        return mobile_code_block(ui, "mermaid", code);
    }

    let show_source = signal(false);
    let copied = signal(false);
    let epoch = signal(0_u64);
    let code_for_copy = code.clone();
    let code_for_expand = code.clone();

    let toggle_btn = press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_h(px(44.))
        .px_2p5()
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .active(|s| s.opacity(0.82).scale(0.96))
        .accessibility_label(move || {
            Some(if show_source.get() {
                "Show Mermaid diagram".into()
            } else {
                "Show Mermaid source".into()
            })
        })
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            show_source.update(|v| *v = !*v);
        })
        .child(dynamic(move || {
            text(if show_source.get() {
                "Diagram"
            } else {
                "Source"
            })
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(MUTED)
            .pointer_events(PointerEvents::None)
        }));

    let copy_btn = press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_h(px(44.))
        .min_w(px(44.))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .active(|s| s.opacity(0.82).scale(0.96))
        .accessibility_label(Some(SharedString::from("Copy Mermaid source")))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            drop(set_clipboard_text(&code_for_copy));
            ui.notify("Copied");
            let next = epoch.get_untracked().wrapping_add(1);
            epoch.set(next);
            copied.set(true);
            set_timeout(std::time::Duration::from_millis(1500), move || {
                if epoch.try_get() == Some(next) {
                    let _ = copied.try_set(false);
                }
            });
        })
        .child(dynamic(move || {
            if copied.get() {
                icon_tinted(Icon::Check, SUCCESS)
                    .w(px(14.))
                    .h(px(14.))
                    .pointer_events(PointerEvents::None)
            } else {
                icon_tinted(Icon::Copy, MUTED)
                    .w(px(14.))
                    .h(px(14.))
                    .pointer_events(PointerEvents::None)
            }
        }));

    let expand_btn = press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_h(px(44.))
        .min_w(px(44.))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .active(|s| s.opacity(0.82).scale(0.96))
        .accessibility_label(Some(SharedString::from("Expand diagram")))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            if let Some(rendered) = ui.render_mermaid_cached(&code_for_expand, current_theme()) {
                state.open_sheet(MobileSheet::ImagePreview(
                    crate::image_preview::ImagePreview {
                        name: "diagram.svg".to_owned(),
                        mime_type: "image/svg+xml".to_owned(),
                        data_base64: rendered.data_base64,
                        width: Some(rendered.width),
                        height: Some(rendered.height),
                    },
                ));
            }
        })
        .child(
            icon_tinted(Icon::Expand, MUTED)
                .w(px(14.))
                .h(px(14.))
                .pointer_events(PointerEvents::None),
        );

    let body = dynamic(move || {
        if show_source.get() {
            return scroll()
                .horizontal()
                .w_full()
                .min_w(px(0.))
                .child(
                    view().min_w(Percentage(1.0)).px_3().py_2p5().child(
                        text(code.clone())
                            .font_family(MONO_FONT)
                            .text_size(px(12.5))
                            .line_height(px(18.5))
                            .text_color(TEXT)
                            .select_text()
                            .flex_shrink_0(),
                    ),
                )
                .into_element();
        }
        let Some(rendered) = ui.render_mermaid_cached(&code, current_theme()) else {
            return scroll()
                .horizontal()
                .w_full()
                .min_w(px(0.))
                .child(
                    view().min_w(Percentage(1.0)).px_3().py_2p5().child(
                        text(code.clone())
                            .font_family(MONO_FONT)
                            .text_size(px(12.5))
                            .line_height(px(18.5))
                            .text_color(TEXT)
                            .select_text()
                            .flex_shrink_0(),
                    ),
                )
                .into_element();
        };
        let (box_w, box_h) =
            canban_ui_kit::mermaid::fit_diagram_box(rendered.width, rendered.height, 310.0, 320.0);
        let preview = crate::image_preview::ImagePreview {
            name: "diagram.svg".to_owned(),
            mime_type: "image/svg+xml".to_owned(),
            data_base64: rendered.data_base64,
            width: Some(rendered.width),
            height: Some(rendered.height),
        };
        view()
            .w_full()
            .min_w(px(0.))
            .p_3()
            .items_center()
            .justify_center()
            .child(
                press_target()
                    .cursor_pointer()
                    .rounded(px(RADIUS_SM))
                    .active(|s| s.opacity(0.84))
                    .accessibility_label(Some(SharedString::from("Open diagram preview")))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        state.open_sheet(MobileSheet::ImagePreview(preview.clone()));
                    })
                    .child(
                        image(rendered.data_uri)
                            .w(px(box_w))
                            .h(px(box_h))
                            .object_fit(nsh_core::ResizeMode::Contain),
                    ),
            )
            .into_element()
    });

    view()
        .w_full()
        .min_w(px(0.))
        .rounded(px(RADIUS))
        .bg(CODE_BG)
        .overflow_hidden()
        .child(
            view()
                .w_full()
                .min_h(px(44.))
                .pl_3()
                .pr_1()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text("mermaid")
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED)
                        .truncate()
                        .min_w(px(0.))
                        .flex_1(),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .flex_shrink_0()
                        .gap_1()
                        .child(toggle_btn)
                        .child(copy_btn)
                        .child(expand_btn),
                ),
        )
        .child(body)
}

/// Unified collapsible mobile code block shared by Chat markdown and Card body views.
/// Renders a compact `36px` header with `44px` `Copy -> ✓ Copied` action, monospace `12.5/18.5`,
/// and collapses blocks over 20 lines behind a `"Show N more lines"` toggle.
pub(crate) fn mobile_code_block(ui: Ui, language: &str, code: String) -> View {
    const COLLAPSE_THRESHOLD: usize = 20;
    let lang_label = if language.trim().is_empty() {
        "code".to_owned()
    } else {
        language.trim().to_owned()
    };
    let all_lines: Vec<&str> = code.lines().collect();
    let total_lines = all_lines.len();
    let collapsible = total_lines > COLLAPSE_THRESHOLD;
    let preview_code = if collapsible {
        all_lines[..COLLAPSE_THRESHOLD].join("\n")
    } else {
        code.clone()
    };
    let remaining_lines = total_lines.saturating_sub(COLLAPSE_THRESHOLD);
    let expanded = signal(false);

    let code_copy = code.clone();
    let copied = signal(false);
    let epoch = signal(0_u64);
    let copy_btn = press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_h(px(44.))
        .min_w(px(44.))
        .px_2p5()
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_1()
        .cursor_pointer()
        .active(|s| s.opacity(0.82).scale(0.96))
        .accessibility_label(Some(SharedString::from("Copy code")))
        .child(dynamic(move || {
            if copied.get() {
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pointer_events(PointerEvents::None)
                    .child(icon_tinted(Icon::Check, SUCCESS).w(px(13.)).h(px(13.)))
                    .child(
                        text("Copied")
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(SUCCESS),
                    )
                    .into_element()
            } else {
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pointer_events(PointerEvents::None)
                    .child(icon_tinted(Icon::Copy, MUTED).w(px(13.)).h(px(13.)))
                    .child(
                        text("Copy")
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(MUTED),
                    )
                    .into_element()
            }
        }))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            drop(set_clipboard_text(&code_copy));
            ui.notify("Copied");
            let next = epoch.get_untracked().wrapping_add(1);
            epoch.set(next);
            copied.set(true);
            set_timeout(std::time::Duration::from_millis(1500), move || {
                if epoch.try_get() == Some(next) {
                    let _ = copied.try_set(false);
                }
            });
        });

    let full_code = code;
    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .rounded(px(RADIUS))
        .bg(CODE_BG)
        .overflow_hidden()
        .child(
            view()
                .w_full()
                .min_h(px(44.))
                .pl_3()
                .pr_1()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(lang_label)
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED)
                        .truncate()
                        .min_w(px(0.))
                        .flex_1(),
                )
                .child(copy_btn),
        )
        .child(
            scroll().horizontal().w_full().min_w(px(0.)).child(
                view().min_w(Percentage(1.0)).px_3().py_2p5().child(
                    text(move || {
                        if !collapsible || expanded.get() {
                            full_code.clone()
                        } else {
                            preview_code.clone()
                        }
                    })
                    .font_family(MONO_FONT)
                    .text_size(px(12.5))
                    .line_height(px(18.5))
                    .text_color(TEXT)
                    .select_text()
                    .flex_shrink_0(),
                ),
            ),
        );

    if collapsible {
        block = block.child(
            press_target()
                .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                .w_full()
                .min_h(px(36.))
                .px_3()
                .py_1p5()
                .border_t_1()
                .border_color(BORDER_SUBTLE)
                .flex_row()
                .items_center()
                .justify_center()
                .active(|s| s.bg(CARD_HOVER))
                .child(
                    text(move || {
                        if expanded.get() {
                            "Show less".to_owned()
                        } else {
                            format!("Show {remaining_lines} more lines")
                        }
                    })
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ACCENT),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    expanded.update(|v| *v = !*v);
                }),
        );
    }

    block
}

/// Slim 1-line actionable connection strip rendered directly under a pushed thread header
/// ONLY when the scoped host is in `Conflict` (`Auth failed`) or `Offline` state.
pub(crate) fn mobile_connection_alert_strip(
    ui: Ui,
    state: MobileState,
    scope_host_id: Option<String>,
) -> View {
    let status_memo = computed(move || active_mobile_ambient_status(ui, scope_host_id.as_deref()));
    view().w_full().flex_shrink_0().child(dynamic(move || {
        let st = status_memo.get();
        let (bg, fg, ic, label) = match st.kind {
            MobileAmbientKind::Conflict => (
                DANGER_SURFACE,
                DANGER,
                Icon::TriangleAlert,
                format!("{} · Reconnect", st.label),
            ),
            MobileAmbientKind::Offline => (
                INSET,
                MUTED,
                Icon::Server,
                "Host offline · Cached".to_owned(),
            ),
            _ => return view().into_element(),
        };
        press_target()
            .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
            .w_full()
            .min_h(px(36.))
            .px_4()
            .py_1p5()
            .border_b_1()
            .border_color(BORDER)
            .bg(bg)
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .active(|s| s.bg(CARD_HOVER))
            .accessibility_label(Some(SharedString::from(label.clone())))
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(icon_tinted(ic, fg).w(px(13.)).h(px(13.)).flex_shrink_0())
                    .child(
                        text(label)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .truncate()
                            .min_w(px(0.)),
                    ),
            )
            .child(
                icon_tinted(Icon::Forward, fg)
                    .w(px(12.))
                    .h(px(12.))
                    .flex_shrink_0(),
            )
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                state.open_sheet(MobileSheet::NetworkSync);
            })
            .into_element()
    }))
}

/// Primary list/card title (`17pt` Semibold, crisp tight tracking).
pub(crate) fn mobile_title(value: impl IntoReactive<SharedString>) -> Text {
    text(value)
        .text_size(px(MOBILE_TITLE))
        .line_height(px(22.))
        .letter_spacing(px(-0.15))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(TEXT)
}

/// Readable mobile body copy (`16pt` Regular, `23pt` line height).
pub(crate) fn mobile_body(value: impl IntoReactive<SharedString>) -> Text {
    text(value)
        .text_size(px(MOBILE_BODY))
        .line_height(px(23.))
        .text_color(TEXT)
}

/// Secondary explanatory copy (`14.5pt` Muted, `20pt` line height).
pub(crate) fn mobile_subhead(value: impl IntoReactive<SharedString>) -> Text {
    text(value)
        .text_size(px(MOBILE_SUBHEAD))
        .line_height(px(20.))
        .text_color(MUTED)
}

/// Metadata/footnote caption (`13pt` Muted, `18pt` line height).
pub(crate) fn mobile_footnote(value: impl IntoReactive<SharedString>) -> Text {
    text(value)
        .text_size(px(MOBILE_FOOTNOTE))
        .line_height(px(18.))
        .text_color(MUTED)
}

/// Tracked uppercase Inset Grouped section header with optional right action.
pub(crate) fn section_header(title: impl Into<SharedString>, trailing: Option<AnyElement>) -> View {
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .px_1()
        .pb_1p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            text(title.into())
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_size(px(MOBILE_SECTION))
                .font_weight(FontWeight::SEMIBOLD)
                .letter_spacing(px(0.6))
                .text_color(MUTED),
        )
        .children(trailing)
}

/// 1px hairline horizontal divider.
pub(crate) fn hairline_divider() -> View {
    view().w_full().h(px(1.)).bg(BORDER)
}

/// 1px hairline horizontal divider with leading inset (e.g. aligning with row title text).
pub(crate) fn hairline_divider_inset(inset: f32) -> View {
    view().w_full().pl(px(inset)).child(hairline_divider())
}

/// Flat hairline-separated list directly on the canvas (no outer border or nested boxes).
pub(crate) fn hairline_list(rows: Vec<AnyElement>) -> View {
    hairline_list_inset(rows, 0.0)
}

/// Flat hairline-separated list directly on the canvas with custom leading divider inset.
pub(crate) fn hairline_list_inset(rows: Vec<AnyElement>, divider_inset: f32) -> View {
    let mut list = view().w_full();
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            list = list.child(if divider_inset > 0.0 {
                hairline_divider_inset(divider_inset)
            } else {
                hairline_divider()
            });
        }
        list = list.child(row);
    }
    list
}

/// Borderless `SURFACE` block for focused decision cards, active agent cards, or diff/code blocks.
pub(crate) fn surface_block() -> View {
    view()
        .w_full()
        .rounded(px(MOBILE_RADIUS))
        .bg(SURFACE)
        .overflow_hidden()
}

/// Legacy alias mapped to flat hairline list with `16pt` inset dividers (zero outer box border).
pub(crate) fn grouped_card(rows: Vec<AnyElement>) -> View {
    hairline_list_inset(rows, 16.0)
}

/// Self-contained horizontal swipe action specification for [`swipe_row`], pairing the visual
/// affordance (label, icon, tone) with its trigger callback so half-configured actions cannot exist.
pub(crate) struct SwipeAction {
    pub label: &'static str,
    pub icon: Icon,
    pub tone: Tone,
    pub on_trigger: Rc<dyn Fn()>,
}

impl SwipeAction {
    fn render_backdrop(&self, align_start: bool) -> View {
        let (bg, fg) = tone_colors(self.tone);
        let icon = icon_tinted(self.icon, fg).w(px(16.)).h(px(16.));
        let lbl = text(self.label)
            .text_size(px(13.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(fg);
        let row = view()
            .h_full()
            .flex_1()
            .px_4()
            .bg(bg)
            .flex_row()
            .items_center()
            .gap_2();
        if align_start {
            row.justify_start().child(icon).child(lbl)
        } else {
            row.justify_end().child(lbl).child(icon)
        }
    }
}

/// Native-thread horizontal swipeable row for Inbox triage (swipe left = Done, swipe right = Defer).
/// Uses NSH's `PanActivation::horizontal` + `pan_values` + `bind_translate_x` so vertical scrolling
/// stays completely uninterrupted and horizontal drags track at 60/120fps on the UI thread.
pub(crate) fn swipe_row(
    content: impl IntoElement,
    swipe_right: Option<SwipeAction>,
    swipe_left: Option<SwipeAction>,
) -> View {
    if swipe_right.is_none() && swipe_left.is_none() {
        return view().w_full().child(content);
    }

    let tx = animated_value(0.0_f32);
    let activation = match (swipe_right.is_some(), swipe_left.is_some()) {
        (true, true) => PanActivation::horizontal(px(12.0), px(12.0)),
        (true, false) => PanActivation::default()
            .active_offset_x(px(12.0))
            .fail_offset_y(px(12.0))
            .direction(PanDirection::Right),
        (false, true) => PanActivation::default()
            .active_offset_x(px(12.0))
            .fail_offset_y(px(12.0))
            .direction(PanDirection::Left),
        (false, false) => PanActivation::horizontal(px(12.0), px(12.0)),
    };

    let backdrop = view()
        .absolute()
        .inset_0()
        .flex_row()
        .items_center()
        .justify_between()
        .pointer_events(PointerEvents::None)
        .child(
            swipe_right
                .as_ref()
                .map(|a| a.render_backdrop(true))
                .unwrap_or_else(|| view().h_full().flex_1().bg(BACKGROUND)),
        )
        .child(
            swipe_left
                .as_ref()
                .map(|a| a.render_backdrop(false))
                .unwrap_or_else(|| view().h_full().flex_1().bg(BACKGROUND)),
        );

    let on_swipe_right = swipe_right.map(|a| a.on_trigger);
    let on_swipe_left = swipe_left.map(|a| a.on_trigger);
    let tx_end = tx;
    let foreground = view()
        .w_full()
        .bg(BACKGROUND)
        .pan_activation(activation)
        .pan_values(Some(&tx), None)
        .bind_translate_x(&tx)
        .on_pan_end(move |e: &PanEvent| {
            let dx = e.translation.x.0;
            let vx = e.velocity_x;
            if !e.cancelled {
                if let Some(cb) = &on_swipe_left
                    && (dx <= -72.0 || (dx <= -36.0 && vx <= -300.0))
                {
                    trigger_haptic(Haptic::Impact(HapticImpact::Light));
                    cb();
                } else if let Some(cb) = &on_swipe_right
                    && (dx >= 72.0 || (dx >= 36.0 && vx >= 300.0))
                {
                    trigger_haptic(Haptic::Impact(HapticImpact::Light));
                    cb();
                }
            }
            let _ = tx_end.spring(0.0, Spring::default());
        })
        .child(content);

    view()
        .w_full()
        .relative()
        .overflow_hidden()
        .bg(BACKGROUND)
        .child(backdrop)
        .child(foreground)
}

/// `32×32` rounded tinted icon medallion matching iOS Settings / Material 3 leading icons.
pub(crate) fn icon_badge(ic: Icon, fg: ThemeColor, bg: ThemeColor) -> View {
    view()
        .flex_shrink_0()
        .w(px(32.))
        .h(px(32.))
        .rounded(px(RADIUS))
        .bg(bg)
        .items_center()
        .justify_center()
        .pointer_events(PointerEvents::None)
        .child(icon_tinted(ic, fg).w(px(17.)).h(px(17.)))
}

/// Standard trailing disclosure chevron (`›`).
pub(crate) fn disclosure_chevron() -> View {
    view()
        .flex_shrink_0()
        .pointer_events(PointerEvents::None)
        .child(icon_tinted(Icon::Forward, MUTED).w(px(15.)).h(px(15.)))
}

fn button_colors(variant: Variant) -> (ThemeColor, ThemeColor, ThemeColor) {
    match variant {
        Variant::Primary => (ACCENT_FILL, CLEAR, ON_ACCENT),
        Variant::Secondary => (INSET, BORDER, TEXT),
        Variant::Danger => (DANGER_SURFACE, DANGER, DANGER),
        Variant::Quiet => (CLEAR, CLEAR, ACCENT),
    }
}

/// Full-width thumb-friendly button (`48pt` height, `16pt` Semibold, haptic feedback).
pub(crate) fn mobile_button(
    label_text: impl IntoReactive<SharedString>,
    variant: Variant,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    mobile_button_inline(label_text, variant, on_press).w_full()
}

/// Same chrome as [`mobile_button`] without the full-width constraint, for
/// horizontal button bars where siblings share one row.
pub(crate) fn mobile_button_inline(
    label_text: impl IntoReactive<SharedString>,
    variant: Variant,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    let (bg, border, fg) = button_colors(variant);
    press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .h(px(MOBILE_BTN_H))
        .px_4()
        .rounded(px(RADIUS))
        .bg(bg)
        .border_1()
        .border_color(border)
        .justify_center()
        .items_center()
        .active(|s| s.opacity(0.75).scale(0.97))
        .focus(|s| s.border_color(ACCENT))
        .disabled_style(|s| s.opacity(0.42))
        .child(
            text(label_text)
                .text_size(px(MOBILE_BODY))
                .letter_spacing(px(-0.1))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg),
        )
        .on_press(move |ev: &()| {
            trigger_haptic(Haptic::Selection);
            on_press(ev);
        })
}

/// Inline card/bar action button (`44pt` height, `14.5pt` Semibold).
pub(crate) fn mobile_inline_button(
    label_text: impl IntoReactive<SharedString>,
    variant: Variant,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    let (bg, border, fg) = button_colors(variant);
    press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_w(px(44.))
        .h(px(MOBILE_INLINE_BTN_H))
        .px_3p5()
        .rounded(px(RADIUS))
        .bg(bg)
        .border_1()
        .border_color(border)
        .justify_center()
        .items_center()
        .active(|s| s.opacity(0.75).scale(0.97))
        .focus(|s| s.border_color(ACCENT))
        .disabled_style(|s| s.opacity(0.42))
        .child(
            text(label_text)
                .text_size(px(MOBILE_SUBHEAD))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg),
        )
        .on_press(move |ev: &()| {
            trigger_haptic(Haptic::Selection);
            on_press(ev);
        })
}

/// Thumb-friendly `48pt` mobile text input (`16pt` text).
pub(crate) fn mobile_field(value: Signal<String>, placeholder: &str) -> nsh_core::element::Input {
    nsh_base::input()
        .value(move || value.get())
        .on_change(move |v: &str| value.set(v.to_owned()))
        .placeholder(placeholder.to_owned())
        .min_h(px(46.))
        .px_3p5()
        .py_0()
        .rounded(px(RADIUS))
        .bg(INSET)
        .border_1()
        .border_color(BORDER)
        .text_size(px(MOBILE_BODY))
        .text_color(TEXT)
        .focus(|s| s.border_color(ACCENT))
}

/// Centered `ContentUnavailableView`-style empty state for mobile screens.
pub(crate) fn empty_state(
    ic: Icon,
    tone: Tone,
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    cta: Option<AnyElement>,
) -> View {
    let (bg, fg) = match tone {
        Tone::Neutral => (SURFACE, MUTED),
        _ => tone_colors(tone),
    };
    let sub: SharedString = subtitle.into();
    let has_sub = !sub.trim().is_empty();
    view()
        .w_full()
        .py(px(48.))
        .px_6()
        .items_center()
        .gap_3()
        .child(
            view()
                .w(px(48.))
                .h(px(48.))
                .rounded(px(RADIUS))
                .bg(bg)
                .items_center()
                .justify_center()
                .child(icon_tinted(ic, fg).w(px(22.)).h(px(22.))),
        )
        .child(
            text(title.into())
                .text_size(px(MOBILE_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .text_center(),
        )
        .children(has_sub.then(move || {
            view()
                .w_full()
                .max_w(px(300.))
                .items_center()
                .child(mobile_subhead(sub).line_height(px(20.)).text_center())
        }))
        .children(cta.map(|btn| view().pt_1().w_full().max_w(px(240.)).child(btn)))
}

/// Native confirmation dialog (`UIAlertController` on iOS, Material `AlertDialog` on Android,
/// `NSAlert` on macOS) for destructive actions such as removing a paired host.
pub(crate) fn confirm_destructive(
    ui: Ui,
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    confirm_label: impl Into<SharedString>,
    on_confirm: impl Fn() + 'static,
) {
    let answer = alert_dialog()
        .title(title)
        .description(message)
        .cancel("cancel", "Cancel")
        .destructive("confirm", confirm_label)
        .show();
    ui.spawn(async move {
        if answer
            .await
            .is_ok_and(|res| res.action.as_deref() == Some("confirm"))
        {
            on_confirm();
        }
    });
}

/// Accessibility label for the compact mobile header reconnect status control.
pub const MOBILE_HEADER_RECONNECT_A11Y_LABEL: &str = "Connection status";

/// Action performed when the user taps the compact mobile header reconnect status indicator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MobileReconnectAction {
    RetryWebSocket,
    ReconnectHost(Option<String>),
    OpenSyncConflicts,
    OpenHostDetail(String),
}

/// Pure, DST-observable state for the compact mobile header reconnect indicator.
/// Returns `None` (zero layout footprint) when all connections and queues are healthy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileHeaderReconnectStatus {
    pub label: String,
    pub tone: Tone,
    pub action: MobileReconnectAction,
    pub live_offline: Option<(HostConnectionState, Option<u64>)>,
    pub pending_total: usize,
}

/// Filters offline hosts shown in mobile offline/reconnect status indicators.
/// On `wasm32` (`is_web == true`), the primary gateway host (`is_local`) is omitted so WebUI
/// relies exclusively on the WebSocket connection state (respecting its reconnect grace window),
/// while still surfacing sync conflicts and offline remote hosts.
pub fn offline_banner_hosts(scoped: &[HostSummary], is_web: bool) -> Vec<&HostSummary> {
    scoped
        .iter()
        .filter(|h| !h.is_connected() && !(is_web && h.is_local))
        .collect()
}

/// Pure projection computing the compact mobile header reconnect indicator state.
pub fn compute_mobile_header_reconnect_status(
    ws_status_label: Option<&str>,
    hosts: &[HostSummary],
    now_ms: u64,
) -> Option<MobileHeaderReconnectStatus> {
    let pending_total: usize = hosts.iter().map(|h| h.pending_mutations).sum();
    if let Some(ws_label) = ws_status_label.map(str::trim).filter(|s| !s.is_empty()) {
        let tone = if ws_label.starts_with("Reconnecting") {
            Tone::Info
        } else {
            Tone::Attention
        };
        return Some(MobileHeaderReconnectStatus {
            label: ws_label.to_owned(),
            tone,
            action: MobileReconnectAction::RetryWebSocket,
            live_offline: None,
            pending_total,
        });
    }

    let conflict_total: usize = hosts.iter().map(|h| h.sync_conflicts).sum();
    if conflict_total > 0 {
        return Some(MobileHeaderReconnectStatus {
            label: format!(
                "{conflict_total} sync issue{}",
                if conflict_total == 1 { "" } else { "s" }
            ),
            tone: Tone::Attention,
            action: MobileReconnectAction::OpenSyncConflicts,
            live_offline: None,
            pending_total,
        });
    }

    let offline_hosts = offline_banner_hosts(hosts, cfg!(target_arch = "wasm32"));
    if !offline_hosts.is_empty() {
        let primary = offline_hosts
            .iter()
            .filter_map(|h| h.next_retry_at.map(|ts| (ts, *h)))
            .min_by_key(|(ts, _)| *ts)
            .map(|(_, h)| h)
            .or_else(|| {
                offline_hosts.iter().copied().find(|h| {
                    matches!(
                        h.connection,
                        HostConnectionState::Connecting | HostConnectionState::Reconnecting { .. }
                    )
                })
            })
            .unwrap_or(offline_hosts[0]);
        let is_reconnecting = matches!(
            primary.connection,
            HostConnectionState::Connecting | HostConnectionState::Reconnecting { .. }
        );
        let label = match &primary.connection {
            HostConnectionState::Connecting | HostConnectionState::Reconnecting { .. } => {
                "Reconnecting…".to_owned()
            }
            HostConnectionState::Updating { .. } => "Updating…".to_owned(),
            HostConnectionState::ApiMismatch { .. } => "Update".to_owned(),
            HostConnectionState::KeyMismatch { .. } => "Key mismatch".to_owned(),
            _ => {
                if let Some(retry_at) = primary.next_retry_at
                    && retry_at > now_ms
                {
                    let secs = retry_at.saturating_sub(now_ms).div_ceil(1000).max(1);
                    format!("Retry in {secs}s")
                } else if pending_total > 0 {
                    format!("Offline · {pending_total} queued")
                } else {
                    "Offline".to_owned()
                }
            }
        };
        let host_id = (offline_hosts.len() == 1).then(|| offline_hosts[0].id.clone());
        let action = if matches!(primary.connection, HostConnectionState::ApiMismatch { .. }) {
            MobileReconnectAction::OpenHostDetail(primary.id.clone())
        } else {
            MobileReconnectAction::ReconnectHost(host_id)
        };
        return Some(MobileHeaderReconnectStatus {
            label,
            tone: if is_reconnecting {
                Tone::Info
            } else {
                Tone::Attention
            },
            action,
            live_offline: Some((primary.connection.clone(), primary.next_retry_at)),
            pending_total,
        });
    }

    if pending_total > 0 {
        return Some(MobileHeaderReconnectStatus {
            label: format!("{pending_total} queued"),
            tone: Tone::Info,
            action: MobileReconnectAction::OpenSyncConflicts,
            live_offline: None,
            pending_total,
        });
    }

    None
}

/// RTT threshold (milliseconds) above which a connected link is considered degraded.
pub const MOBILE_AMBIENT_DEGRADED_RTT_MS: u64 = 2_500;

/// Six-state ambient network & sync classification for the zero-jump `44×44` header indicator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MobileAmbientKind {
    Connected,
    Syncing,
    Degraded,
    Reconnecting,
    Offline,
    Conflict,
}

/// Pure, DST-observable state for the fixed `44×44` mobile ambient network & sync status control
/// and `MobileSheet::NetworkSync`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileAmbientStatus {
    pub kind: MobileAmbientKind,
    pub badge_count: usize,
    pub pending_total: usize,
    pub conflict_total: usize,
    pub rtt_ms: Option<u64>,
    pub last_synced_at: Option<u64>,
    pub label: String,
    pub show_progress_hairline: bool,
    pub reconnect_action: Option<MobileReconnectAction>,
}

fn format_ambient_badge(count: usize) -> String {
    if count > 99 {
        "99+".to_owned()
    } else {
        count.to_string()
    }
}

/// Pure projection computing the unified 6-state ambient network & sync status.
pub fn compute_mobile_ambient_status_for_target(
    ws_status_label: Option<&str>,
    hosts: &[HostSummary],
    _now_ms: u64,
    is_web: bool,
) -> MobileAmbientStatus {
    let pending_total: usize = hosts.iter().map(|h| h.pending_mutations).sum();
    let conflict_total: usize = hosts.iter().map(|h| h.sync_conflicts).sum();
    let last_synced_at = hosts.iter().filter_map(|h| h.last_synced_at).max();
    let max_rtt_ms = hosts
        .iter()
        .filter_map(|h| match h.connection {
            HostConnectionState::Connected { rtt_ms, .. } => Some(rtt_ms),
            _ => None,
        })
        .max();

    let auth_or_compat_host = hosts.iter().find(|h| {
        matches!(
            h.connection,
            HostConnectionState::AuthFailed { .. }
                | HostConnectionState::KeyMismatch { .. }
                | HostConnectionState::ApiMismatch { .. }
        )
    });

    if conflict_total > 0 || auth_or_compat_host.is_some() {
        let error_hosts = hosts
            .iter()
            .filter(|h| {
                matches!(
                    h.connection,
                    HostConnectionState::AuthFailed { .. }
                        | HostConnectionState::KeyMismatch { .. }
                        | HostConnectionState::ApiMismatch { .. }
                )
            })
            .count();
        let badge_count = if conflict_total > 0 {
            conflict_total
        } else {
            error_hosts.max(1)
        };
        let label = if conflict_total > 0 {
            format!(
                "{conflict_total} sync issue{}",
                if conflict_total == 1 { "" } else { "s" }
            )
        } else if let Some(h) = auth_or_compat_host {
            match h.connection {
                HostConnectionState::KeyMismatch { .. } => "Key mismatch".to_owned(),
                HostConnectionState::AuthFailed { .. } => "Auth failed".to_owned(),
                HostConnectionState::ApiMismatch { .. } => "Update required".to_owned(),
                _ => "Sync issue".to_owned(),
            }
        } else {
            "Sync issue".to_owned()
        };
        let reconnect_action = if conflict_total > 0 {
            Some(MobileReconnectAction::OpenSyncConflicts)
        } else if let Some(h) = auth_or_compat_host {
            if matches!(h.connection, HostConnectionState::ApiMismatch { .. }) {
                Some(MobileReconnectAction::OpenHostDetail(h.id.clone()))
            } else {
                Some(MobileReconnectAction::ReconnectHost(Some(h.id.clone())))
            }
        } else {
            None
        };
        return MobileAmbientStatus {
            kind: MobileAmbientKind::Conflict,
            badge_count,
            pending_total,
            conflict_total,
            rtt_ms: max_rtt_ms,
            last_synced_at,
            label,
            show_progress_hairline: false,
            reconnect_action,
        };
    }

    let ws_trimmed = ws_status_label.map(str::trim).filter(|s| !s.is_empty());
    let offline_hosts = offline_banner_hosts(hosts, is_web);
    let has_ws_reconnecting = ws_trimmed.is_some_and(|s| s.starts_with("Reconnecting"));
    let has_ws_offline = ws_trimmed.is_some() && !has_ws_reconnecting;
    let has_host_offline = offline_hosts
        .iter()
        .any(|h| matches!(h.connection, HostConnectionState::Offline { .. }));
    let has_host_reconnecting = offline_hosts.iter().any(|h| {
        matches!(
            h.connection,
            HostConnectionState::Connecting
                | HostConnectionState::Reconnecting { .. }
                | HostConnectionState::Updating { .. }
        )
    });

    if has_ws_offline || has_host_offline {
        let host_action = if has_ws_offline {
            MobileReconnectAction::RetryWebSocket
        } else {
            let host_id = (offline_hosts.len() == 1).then(|| offline_hosts[0].id.clone());
            MobileReconnectAction::ReconnectHost(host_id)
        };
        return MobileAmbientStatus {
            kind: MobileAmbientKind::Offline,
            badge_count: pending_total,
            pending_total,
            conflict_total: 0,
            rtt_ms: None,
            last_synced_at,
            label: "Offline · Cached".to_owned(),
            show_progress_hairline: false,
            reconnect_action: Some(host_action),
        };
    }

    if has_ws_reconnecting || has_host_reconnecting {
        let host_action = if has_ws_reconnecting {
            MobileReconnectAction::RetryWebSocket
        } else {
            let host_id = (offline_hosts.len() == 1).then(|| offline_hosts[0].id.clone());
            MobileReconnectAction::ReconnectHost(host_id)
        };
        return MobileAmbientStatus {
            kind: MobileAmbientKind::Reconnecting,
            badge_count: pending_total,
            pending_total,
            conflict_total: 0,
            rtt_ms: None,
            last_synced_at,
            label: "Reconnecting".to_owned(),
            show_progress_hairline: true,
            reconnect_action: Some(host_action),
        };
    }

    if let Some(rtt) = max_rtt_ms
        && rtt >= MOBILE_AMBIENT_DEGRADED_RTT_MS
    {
        return MobileAmbientStatus {
            kind: MobileAmbientKind::Degraded,
            badge_count: pending_total,
            pending_total,
            conflict_total: 0,
            rtt_ms: Some(rtt),
            last_synced_at,
            label: format!("Slow · {rtt}ms"),
            show_progress_hairline: pending_total > 0,
            reconnect_action: None,
        };
    }

    if pending_total > 0 {
        return MobileAmbientStatus {
            kind: MobileAmbientKind::Syncing,
            badge_count: pending_total,
            pending_total,
            conflict_total: 0,
            rtt_ms: max_rtt_ms,
            last_synced_at,
            label: format!("Syncing · {pending_total}"),
            show_progress_hairline: true,
            reconnect_action: None,
        };
    }

    MobileAmbientStatus {
        kind: MobileAmbientKind::Connected,
        badge_count: 0,
        pending_total: 0,
        conflict_total: 0,
        rtt_ms: max_rtt_ms,
        last_synced_at,
        label: "Connected".to_owned(),
        show_progress_hairline: false,
        reconnect_action: None,
    }
}

/// Pure projection computing the unified 6-state ambient network & sync status for the active target.
pub fn compute_mobile_ambient_status(
    ws_status_label: Option<&str>,
    hosts: &[HostSummary],
    now_ms: u64,
) -> MobileAmbientStatus {
    compute_mobile_ambient_status_for_target(
        ws_status_label,
        hosts,
        now_ms,
        cfg!(target_arch = "wasm32"),
    )
}

pub(crate) fn active_mobile_ambient_status(
    ui: Ui,
    scope_host_id: Option<&str>,
) -> MobileAmbientStatus {
    #[cfg(target_arch = "wasm32")]
    let ws_label = if crate::backend_web::ws_banner_visible() {
        match crate::backend_web::ws_connection_state() {
            crate::backend_web::WsConnectionState::Disconnected => Some("Offline"),
            crate::backend_web::WsConnectionState::Reconnecting => Some("Reconnecting…"),
            crate::backend_web::WsConnectionState::Connected => None,
        }
    } else {
        None
    };
    #[cfg(not(target_arch = "wasm32"))]
    let ws_label: Option<&str> = None;

    let hosts = mobile_hosts(ui);
    let scoped: Vec<HostSummary> = match scope_host_id {
        Some(hid) => hosts.into_iter().filter(|h| h.id == hid).collect(),
        None => hosts,
    };
    compute_mobile_ambient_status(ws_label, &scoped, ui.now_ms())
}

/// Native iOS navigation-bar `HeaderItem` for the ambient network & sync indicator.
/// Tapping opens `MobileSheet::NetworkSync` on any screen.
pub(crate) fn ios_header_reconnect_item(
    ui: Ui,
    state: MobileState,
    scope_host_id: Option<&str>,
) -> Option<HeaderItem> {
    let st = active_mobile_ambient_status(ui, scope_host_id);
    let symbol = match st.kind {
        MobileAmbientKind::Conflict => "exclamationmark.triangle",
        MobileAmbientKind::Offline => "wifi.slash",
        MobileAmbientKind::Reconnecting | MobileAmbientKind::Syncing => {
            "arrow.triangle.2.circlepath"
        }
        MobileAmbientKind::Degraded => "exclamationmark.circle",
        MobileAmbientKind::Connected => "circle.fill",
    };
    Some(
        HeaderItem::symbol(symbol)
            .key("mobile-reconnect-status")
            .label(st.label)
            .on_press(move || {
                trigger_haptic(Haptic::Selection);
                state.open_sheet(MobileSheet::NetworkSync);
            }),
    )
}

/// Subtle `2px` non-shifting progress hairline overlaid on the header bottom border while
/// `Syncing` or `Reconnecting`.
pub(crate) fn mobile_header_progress_hairline(ui: Ui, scope_host_id: Option<String>) -> View {
    let hairline_state = computed(move || {
        let st = active_mobile_ambient_status(ui, scope_host_id.as_deref());
        (st.show_progress_hairline, st.kind)
    });
    view()
        .absolute()
        .bottom_0()
        .left_0()
        .right_0()
        .h(px(2.))
        .pointer_events(PointerEvents::None)
        .child(dynamic(move || {
            let (show, kind) = hairline_state.get();
            if !show {
                return view().hidden();
            }
            let color = match kind {
                MobileAmbientKind::Reconnecting | MobileAmbientKind::Degraded => ATTENTION,
                _ => ACCENT,
            };
            let bar = view()
                .relative()
                .w_full()
                .h(px(2.))
                .pointer_events(PointerEvents::None);
            if cfg!(target_arch = "wasm32") {
                bar.app_class("canban-progress-sweep")
                    .bg(CLEAR)
                    .text_color(color)
            } else {
                bar.bg(color).opacity(0.85)
            }
        }))
}

/// Always-glanceable, 0px-layout-jump, fixed `44×44` ambient network & sync status button.
/// Tapping opens `MobileSheet::NetworkSync` without clearing drafts or blocking background UI.
pub(crate) fn mobile_header_reconnect_indicator(
    ui: Ui,
    state: MobileState,
    scope_host_id: Option<String>,
) -> impl IntoElement {
    let status_memo = computed(move || active_mobile_ambient_status(ui, scope_host_id.as_deref()));

    press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .w(px(44.))
        .h(px(44.))
        .min_w(px(44.))
        .min_h(px(44.))
        .flex_shrink_0()
        .relative()
        .rounded_full()
        .bg(CLEAR)
        .items_center()
        .justify_center()
        .cursor_pointer()
        .active(|s| s.opacity(0.65).scale(0.94))
        .accessibility_label(Some(SharedString::from(MOBILE_HEADER_RECONNECT_A11Y_LABEL)))
        .child(dynamic(move || {
            let st = status_memo.get();
            let center_mark: AnyElement = match st.kind {
                MobileAmbientKind::Conflict => view()
                    .w(px(9.))
                    .h(px(9.))
                    .rounded_full()
                    .bg(DANGER)
                    .pointer_events(PointerEvents::None)
                    .into_element(),
                MobileAmbientKind::Offline | MobileAmbientKind::Degraded => view()
                    .w(px(8.))
                    .h(px(8.))
                    .rounded_full()
                    .bg(ATTENTION)
                    .pointer_events(PointerEvents::None)
                    .into_element(),
                MobileAmbientKind::Reconnecting => view()
                    .w(px(8.))
                    .h(px(8.))
                    .rounded_full()
                    .bg(ATTENTION)
                    .app_class("canban-breathe")
                    .pointer_events(PointerEvents::None)
                    .into_element(),
                MobileAmbientKind::Syncing => view()
                    .w(px(8.))
                    .h(px(8.))
                    .rounded_full()
                    .bg(ACCENT)
                    .app_class("canban-breathe")
                    .pointer_events(PointerEvents::None)
                    .into_element(),
                MobileAmbientKind::Connected => view()
                    .w(px(7.))
                    .h(px(7.))
                    .rounded_full()
                    .bg(SUCCESS)
                    .opacity(0.8)
                    .pointer_events(PointerEvents::None)
                    .into_element(),
            };
            let badge_bg = match st.kind {
                MobileAmbientKind::Conflict => DANGER_FILL,
                MobileAmbientKind::Offline
                | MobileAmbientKind::Reconnecting
                | MobileAmbientKind::Degraded => ATTENTION_FILL,
                MobileAmbientKind::Syncing | MobileAmbientKind::Connected => ACCENT_FILL,
            };
            let badge_el = (st.badge_count > 0).then(|| {
                view()
                    .absolute()
                    .top(px(5.))
                    .right(px(3.))
                    .min_w(px(16.))
                    .h(px(16.))
                    .px_1()
                    .rounded_full()
                    .bg(badge_bg)
                    .items_center()
                    .justify_center()
                    .pointer_events(PointerEvents::None)
                    .child(
                        text(format_ambient_badge(st.badge_count))
                            .text_size(px(10.))
                            .line_height(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ON_ACCENT)
                            .tabular_nums(),
                    )
            });

            view()
                .w(px(44.))
                .h(px(44.))
                .relative()
                .items_center()
                .justify_center()
                .pointer_events(PointerEvents::None)
                .child(center_mark)
                .children(badge_el)
        }))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.open_sheet(MobileSheet::NetworkSync);
        })
}

/// Platform-adaptive 3-tab bottom bar:
/// - iOS / Android: permanently mounted native `TabBar` (`UITabBar` / Material 3 navigation bar)
///   so `NavPage::hides_bottom_bar_when_pushed(true)` animates smoothly on push/pop transitions
/// - Desktop Gallery: phone-frame styled tab bar.
pub(crate) fn mobile_tab_bar(
    tab: Signal<super::MobileTab>,
    chats_badge: impl Fn() -> usize + Copy + 'static,
    hidden: impl Fn() -> bool + Copy + 'static,
    is_web: bool,
    on_select: impl Fn(super::MobileTab) + Clone + 'static,
) -> View {
    if is_mobile_os() {
        let (chats_icon, board_icon, settings_icon) = if is_ios() {
            (
                "bubble.left.and.bubble.right.fill",
                "rectangle.3.group.fill",
                "gearshape.fill",
            )
        } else {
            ("tab_chats", "tab_board", "tab_settings")
        };
        let items = move || {
            let count = chats_badge();
            let badge_val = (count > 0).then(|| format_ambient_badge(count));
            let mut chats_item = TabBarItem::new("Chats").icon(chats_icon);
            if let Some(b) = badge_val {
                chats_item = chats_item.badge(b);
            }
            vec![
                chats_item,
                TabBarItem::new("Board").icon(board_icon),
                TabBarItem::new("Settings").icon(settings_icon),
            ]
        };
        return view()
            .w_full()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .pointer_events(PointerEvents::BoxNone)
            .child(
                tab_bar()
                    .items(items)
                    .selected_index(move || tab.get().index())
                    .on_change(move |idx: &u32| {
                        if let Some(next) = super::MobileTab::from_index(*idx) {
                            trigger_haptic(Haptic::Selection);
                            on_select(next);
                        }
                    }),
            );
    }

    let build_bar = move || {
        let tabs = [
            (super::MobileTab::Chats, "Chats", Icon::MessageSquare),
            (super::MobileTab::Board, "Board", Icon::Board),
            (super::MobileTab::Settings, "Settings", Icon::Settings),
        ];
        let row = view()
            .w_full()
            .h(px(54.))
            .pt_1()
            .pb(px(2.))
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .justify_around()
            .children(tabs.into_iter().map({
                let value = on_select.clone();
                move |(t, title, ic)| {
                    let on_sel = value.clone();
                    let is_badge_tab = t == super::MobileTab::Chats;
                    let is_active = computed(move || tab.get() == t);
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .flex_1()
                        .h_full()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_0p5()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.82).scale(0.96))
                        .accessibility_label(Some(SharedString::from(title)))
                        .child(
                            view()
                                .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                                .relative()
                                .w(px(48.))
                                .h(px(28.))
                                .rounded_full()
                                .bg(move || {
                                    if is_active.get() {
                                        SELECTED.resolve()
                                    } else {
                                        CLEAR.resolve()
                                    }
                                })
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .child(dynamic(move || {
                                    let active = is_active.get();
                                    icon_tinted(ic, if active { ACCENT } else { MUTED })
                                        .w(px(19.))
                                        .h(px(19.))
                                }))
                                .children(is_badge_tab.then(|| {
                                    when(
                                        move || chats_badge() > 0,
                                        move || {
                                            view()
                                                .absolute()
                                                .top(px(-2.))
                                                .right(px(2.))
                                                .min_w(px(18.))
                                                .h(px(18.))
                                                .px_1()
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .border_2()
                                                .border_color(SURFACE)
                                                .bg(ACCENT_FILL)
                                                .items_center()
                                                .justify_center()
                                                .pointer_events(PointerEvents::None)
                                                .child(
                                                    text(move || {
                                                        format_ambient_badge(chats_badge())
                                                    })
                                                    .text_size(px(10.))
                                                    .line_height(px(12.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(ON_ACCENT)
                                                    .tabular_nums(),
                                                )
                                        },
                                    )
                                })),
                        )
                        .child(
                            text(title)
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || if is_active.get() { ACCENT } else { MUTED }),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            on_sel(t);
                        })
                }
            }));

        let mut bar = view()
            .app_class(if is_web {
                "canban-mobile-tab-bar canban-glass-bar"
            } else {
                "canban-mobile-tab-bar"
            })
            .label("Mobile tab bar")
            .w_full()
            .flex_col()
            .flex_shrink_0()
            .border_t_1()
            .border_color(BORDER)
            .bg(SURFACE)
            .child(row);
        if is_web {
            bar = bar.child(
                view()
                    .w_full()
                    .flex_shrink_0()
                    .h(move || px((web_tab_bar_height_now() - 55.0).max(0.0))),
            );
        }
        bar
    };

    view().w_full().child(when(
        move || !hidden() && effective_keyboard_height() <= 0.0,
        build_bar,
    ))
}

/// Tactile segmented control shared across iOS, Android, and Gallery.
pub(crate) fn mobile_segmented_control(
    titles: &'static [&'static str],
    selected_index: impl Fn() -> usize + Copy + 'static,
    on_select: impl Fn(usize) + Copy + 'static,
) -> View {
    view()
        .w_full()
        .min_h(px(44.))
        .items_center()
        .justify_center()
        .child(
            view()
                .w_full()
                .h(px(36.))
                .p_0p5()
                .rounded(px(RADIUS))
                .bg(INSET)
                .flex_row()
                .items_center()
                .gap_0p5()
                .children(titles.iter().enumerate().map(move |(idx, title)| {
                    let active = move || selected_index() == idx;
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .flex_1()
                        .min_h(px(44.))
                        .h(px(44.))
                        .accessibility_label(format!("Show {title}"))
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.72).scale(0.97))
                        .child(
                            view()
                                .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                                .w_full()
                                .h(px(32.))
                                .rounded(px(RADIUS))
                                .items_center()
                                .justify_center()
                                .pointer_events(PointerEvents::None)
                                .bg(move || {
                                    if active() {
                                        ELEVATED.resolve()
                                    } else {
                                        CLEAR.resolve()
                                    }
                                })
                                .child(
                                    text(*title)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(move || {
                                            if active() {
                                                TEXT.resolve()
                                            } else {
                                                MUTED.resolve()
                                            }
                                        }),
                                ),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            on_select(idx);
                        })
                })),
        )
}

/// Platform-consistent switch control with haptic feedback and a >=44x44px touch target.
pub(crate) fn mobile_switch(
    checked: impl Fn() -> bool + Copy + 'static,
    a11y_label: &'static str,
    on_change: impl Fn(bool) + Clone + 'static,
) -> View {
    let cb = on_change;
    view().child(
        press_target()
            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
            .min_w(px(44.))
            .min_h(px(44.))
            .items_center()
            .justify_center()
            .active(|s| s.opacity(0.75).scale(0.94))
            .accessibility_label(move || {
                Some(SharedString::from(format!(
                    "{a11y_label}: {}",
                    if checked() { "on" } else { "off" }
                )))
            })
            .child(
                view()
                    .w(px(44.))
                    .h(px(26.))
                    .p_0p5()
                    .rounded_full()
                    .border_1()
                    .flex_row()
                    .items_center()
                    .pointer_events(PointerEvents::None)
                    .bg(move || {
                        if checked() {
                            ACCENT_FILL.resolve()
                        } else {
                            INSET.resolve()
                        }
                    })
                    .border_color(move || {
                        if checked() {
                            ACCENT_FILL.resolve()
                        } else {
                            BORDER.resolve()
                        }
                    })
                    .justify_start()
                    .child(
                        view()
                            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                            .w(px(20.))
                            .h(px(20.))
                            .rounded_full()
                            .bg(ON_ACCENT)
                            .translate_x(move || px(if checked() { 18. } else { 0. }))
                            .pointer_events(PointerEvents::None),
                    ),
            )
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                cb(!checked());
            }),
    )
}

/// Native mobile `PageSheet` (`UISheetPresentationController` on iOS, ModalBottomSheet on Android,
/// animated `.nsh-modal` PageSheet on Web) or contained bottom-sheet overlay inside Desktop Gallery phone frames.
pub(crate) fn mobile_sheet(
    title: String,
    medium_default: bool,
    on_close: Rc<dyn Fn()>,
    body: impl IntoElement + 'static,
) -> View {
    let close_btn = on_close.clone();
    let title_row = view()
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(view().w(px(56.)).flex_shrink_0())
        .child(
            text(title)
                .text_size(px(MOBILE_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .text_center()
                .truncate()
                .flex_1()
                .min_w(px(0.)),
        )
        .child(
            press_target()
                .min_w(px(56.))
                .min_h(px(44.))
                .px_2()
                .items_end()
                .justify_center()
                .active(|s| s.opacity(0.65))
                .child(
                    text("Done")
                        .text_size(px(MOBILE_BODY))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ACCENT),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    close_btn();
                }),
        );

    let header_bar = view()
        .w_full()
        .flex_shrink_0()
        .relative()
        .min_h(px(54.))
        .px_4()
        .pt_1p5()
        .pb_1()
        .border_b_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .flex_col()
        .items_center()
        .gap_0p5()
        .children((!is_mobile_os()).then(|| {
            view()
                .w(px(36.))
                .h(px(4.))
                .rounded_full()
                .bg(MUTED)
                .opacity(0.45)
                .flex_shrink_0()
        }))
        .child(title_row);

    let body_scroll = scroll().flex_1().min_h(px(0.)).child(
        view()
            .w_full()
            .p_4()
            .gap_4()
            .pb(move || {
                let safe_b = if effective_keyboard_height() > 0.0 {
                    0.0
                } else {
                    safe_area().bottom.0
                };
                px(32.0 + safe_b)
            })
            .child(body),
    );

    if is_mobile_os() {
        let on_cancel_cb = on_close.clone();
        let on_close_cb = on_close;
        return view().child(
            dialog()
                .presentation(ModalPresentation::PageSheet)
                .detents(vec![SheetDetent::Medium, SheetDetent::Large])
                .default_detent(Some(if medium_default {
                    SheetDetent::Medium
                } else {
                    SheetDetent::Large
                }))
                .grabber(true)
                .close_on_swipe(true)
                .close_on_backdrop_press(true)
                .close_on_escape(true)
                .on_cancel(move |_: &()| on_cancel_cb())
                .on_close(move |_: &()| on_close_cb())
                .child(
                    view()
                        .size_full()
                        .flex_col()
                        .min_h(px(0.))
                        .bg(SURFACE)
                        .child(header_bar)
                        .child(body_scroll),
                ),
        );
    }

    let on_backdrop = on_close.clone();
    let sheet_card = if cfg!(target_arch = "wasm32") {
        // On Mobile Web (`wasm32`), `nsh.js::bindModalSwipeDismiss` is the single owner
        // of modal swipe-down dismissal; do not attach a competing Rust pan gesture here.
        let header_wrap = view()
            .w_full()
            .flex_col()
            .flex_shrink_0()
            .app_class("canban-mobile-sheet-header")
            .label("Mobile sheet header")
            .child(header_bar);
        view()
            .w_full()
            .max_w(px(720.))
            .flex_col()
            .app_class("canban-mobile-sheet canban-sheet-up")
            .label("Mobile sheet")
            .h(Percentage(if medium_default { 0.62 } else { 0.88 }))
            .max_h(Percentage(0.92))
            .min_h(px(0.))
            .flex_shrink(1.)
            .rounded_t(px(22.))
            .border_t_1()
            .border_color(BORDER)
            .bg(SURFACE)
            .overflow_hidden()
            .on_press(|_: &PressEvent| {})
            .child(header_wrap)
            .child(
                view()
                    .w_full()
                    .flex_1()
                    .min_h(px(0.))
                    .bg(SURFACE)
                    .child(body_scroll),
            )
    } else {
        let ty = animated_value(0.0_f32);
        let ty_end = ty;
        let on_pan_dismiss = on_close.clone();
        let drag_activation = PanActivation::default()
            .active_offset_y(px(8.0))
            .fail_offset_x(px(16.0))
            .direction(PanDirection::Down);
        let drag_header = view()
            .w_full()
            .flex_col()
            .flex_shrink_0()
            .app_class("canban-mobile-sheet-header")
            .label("Mobile sheet header")
            .pan_activation(drag_activation)
            .pan_values(None, Some(&ty))
            .on_pan_end(move |e: &PanEvent| {
                let dy = e.translation.y.0;
                let vy = e.velocity_y;
                if !e.cancelled && (dy >= 72.0 || (dy >= 28.0 && vy >= 320.0)) {
                    trigger_haptic(Haptic::Selection);
                    on_pan_dismiss();
                } else {
                    let _ = ty_end.spring(0.0, Spring::default());
                }
            })
            .child(header_bar);
        view()
            .w_full()
            .max_w(px(720.))
            .flex_col()
            .app_class("canban-mobile-sheet")
            .label("Mobile sheet")
            .h(Percentage(if medium_default { 0.62 } else { 0.88 }))
            .max_h(Percentage(0.92))
            .min_h(px(0.))
            .flex_shrink(1.)
            .rounded_t(px(22.))
            .border_t_1()
            .border_color(BORDER)
            .bg(SURFACE)
            .overflow_hidden()
            .bind_translate_y(&ty)
            .on_press(|_: &PressEvent| {})
            .child(drag_header)
            .child(
                view()
                    .w_full()
                    .flex_1()
                    .min_h(px(0.))
                    .bg(SURFACE)
                    .child(body_scroll),
            )
    };

    let sheet_scrim = view()
        .absolute()
        .inset_0()
        .app_class("canban-mobile-sheet-scrim canban-scrim-fade")
        .bg(modal_scrim())
        .on_press(move |_: &PressEvent| on_backdrop());

    let sheet_overlay = view()
        .size_full()
        .relative()
        .flex_col()
        .items_center()
        .justify_end()
        .app_class("canban-mobile-sheet-backdrop")
        .label("Mobile sheet backdrop")
        .child(sheet_scrim)
        .child(sheet_card);

    if cfg!(target_arch = "wasm32") {
        let on_cancel_cb = on_close.clone();
        let on_close_cb = on_close;
        return view().child(
            dialog()
                .close_on_escape(true)
                .on_cancel(move |_: &()| on_cancel_cb())
                .on_close(move |_: &()| on_close_cb())
                .child(sheet_overlay),
        );
    }

    view().absolute().inset_0().child(sheet_overlay)
}

/// Concise host connection badge for Host rows & pickers.
/// On `wasm32` (`is_web == true`), `summary.is_local` represents the browser's gateway host,
/// so its live `connection` state is inspected instead of hardcoding `"Connected"`.
pub fn host_connection_status_for_target(summary: &HostSummary, is_web: bool) -> (String, Tone) {
    if summary.is_local && !is_web {
        return ("Connected".into(), Tone::Success);
    }
    let label = summary.connection.short_status();
    let tone = match &summary.connection {
        canban_types::HostConnectionState::Connected { .. } => Tone::Success,
        canban_types::HostConnectionState::Connecting
        | canban_types::HostConnectionState::Updating { .. }
        | canban_types::HostConnectionState::Reconnecting { .. } => Tone::Info,
        canban_types::HostConnectionState::AuthFailed { .. }
        | canban_types::HostConnectionState::KeyMismatch { .. } => Tone::Danger,
        canban_types::HostConnectionState::ApiMismatch { .. }
        | canban_types::HostConnectionState::Offline { .. } => Tone::Attention,
    };
    (label, tone)
}

/// Concise host connection badge for Host rows & pickers.
pub fn host_connection_status(summary: &HostSummary) -> (String, Tone) {
    host_connection_status_for_target(summary, cfg!(target_arch = "wasm32"))
}
