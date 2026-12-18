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

/// Shared Mobile floating rounded input container aligned with Desktop composer card tokens.
pub fn mobile_composer_card() -> View {
    view()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(44.))
        .justify_center()
        .rounded(px(10.))
        .bg(SURFACE)
        .border_1()
        .border_color(BORDER)
        .overflow_hidden()
        .px_3()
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
    use nsh_core::{
        ApproxTextEngine, Core, EllipsizeMode, EventKind, EventMask, EventPayload, MountItem,
        NodeId, ROOT_ID,
        element::Root,
        geometry::{Bounds, Points, point, size},
        time::Clock,
    };
    use std::{
        collections::BTreeMap,
        time::{Duration, UNIX_EPOCH},
    };

    type Rect = (f32, f32, f32, f32);

    #[derive(Default)]
    struct TestNode {
        label: Option<String>,
        text: String,
        events: EventMask,
        parent: Option<NodeId>,
        frame: Option<Bounds<Points>>,
        disabled: bool,
        overflow_hidden: bool,
        hidden: bool,
        max_lines: Option<usize>,
        ellipsize: EllipsizeMode,
    }

    #[derive(Default)]
    struct TestMount {
        nodes: BTreeMap<NodeId, TestNode>,
    }

    impl TestMount {
        fn pump(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock, ticks: usize) {
            let mut events = Vec::new();
            for _ in 0..ticks {
                clock.advance_to(clock.now() + Duration::from_millis(20));
                core.run_frame(clock.now());
                core.run_component_tasks();
                events.clear();
                core.take_events(&mut events);
                for ev in events.drain(..) {
                    if let nsh_core::element::JsEvent::Event(id, kind, payload) = ev {
                        let _ = core.component_event(id, kind, &payload);
                    }
                }
                let Some(batch) = core.commit() else {
                    if !core.wants_frame() {
                        continue;
                    }
                    continue;
                };
                for item in batch.items {
                    match item {
                        MountItem::Create { id, .. } => {
                            self.nodes.insert(id, TestNode::default());
                        }
                        MountItem::Remove { id } => {
                            self.nodes.entry(id).or_default().parent = None;
                        }
                        MountItem::Delete { id } => {
                            self.nodes.remove(&id);
                        }
                        MountItem::Insert { child, parent, .. } => {
                            self.nodes.entry(child).or_default().parent = Some(parent);
                        }
                        MountItem::Events { id, events } => {
                            self.nodes.entry(id).or_default().events = events;
                        }
                        MountItem::ViewProps { id, props } => {
                            let node = self.nodes.entry(id).or_default();
                            node.label =
                                props.accessibility.label.as_ref().map(ToString::to_string);
                            node.disabled = props.accessibility.state.disabled;
                        }
                        MountItem::AccessibilityLabel { id, label } => {
                            self.nodes.entry(id).or_default().label =
                                label.as_ref().map(ToString::to_string);
                        }
                        MountItem::ViewStyle { id, style } => {
                            let node = self.nodes.entry(id).or_default();
                            node.overflow_hidden = style.overflow_hidden;
                            node.hidden = style.hidden;
                        }
                        MountItem::Text { id, text, .. } => {
                            let node = self.nodes.entry(id).or_default();
                            node.text.clone_from(&text.text);
                            node.max_lines =
                                (text.max_lines > 0).then_some(text.max_lines as usize);
                            node.ellipsize = text.ellipsize;
                        }
                        MountItem::Frame { id, frame } => {
                            self.nodes.entry(id).or_default().frame = Some(frame);
                        }
                        _ => {}
                    }
                }
            }
        }

        fn is_attached_visible(&self, id: NodeId) -> bool {
            let Some(node) = self.nodes.get(&id) else {
                return false;
            };
            if node.hidden || node.parent.is_none() {
                return false;
            }
            let mut cur = node.parent;
            while let Some(pid) = cur {
                if pid == ROOT_ID {
                    return true;
                }
                let Some(pnode) = self.nodes.get(&pid) else {
                    return false;
                };
                if pnode.hidden {
                    return false;
                }
                cur = pnode.parent;
            }
            false
        }

        fn attached_visible_node_count(&self) -> usize {
            self.nodes
                .keys()
                .filter(|&&id| self.is_attached_visible(id))
                .count()
        }

        fn abs_rect(&self, id: NodeId) -> Option<Rect> {
            let frame = self.nodes.get(&id)?.frame?;
            let mut x = frame.origin.x.0;
            let mut y = frame.origin.y.0;
            let mut cur = self.nodes.get(&id)?.parent;
            while let Some(pid) = cur {
                let Some(pnode) = self.nodes.get(&pid) else {
                    break;
                };
                if let Some(pframe) = pnode.frame {
                    x += pframe.origin.x.0;
                    y += pframe.origin.y.0;
                }
                cur = pnode.parent;
            }
            Some((x, y, frame.size.width.0, frame.size.height.0))
        }

        fn find_by_label(&self, expected: &str) -> Vec<NodeId> {
            self.nodes
                .iter()
                .filter_map(|(&id, n)| {
                    (self.is_attached_visible(id) && n.label.as_deref() == Some(expected))
                        .then_some(id)
                })
                .collect()
        }

        fn find_by_text(&self, expected: &str) -> Option<NodeId> {
            self.nodes.iter().find_map(|(&id, n)| {
                (self.is_attached_visible(id) && n.text == expected).then_some(id)
            })
        }

        fn has_text(&self, expected: &str) -> bool {
            self.find_by_text(expected).is_some()
        }

        fn mouse_enter_ancestors(&self, start: NodeId) -> Vec<NodeId> {
            let mut out = Vec::new();
            let mut cur = Some(start);
            while let Some(id) = cur {
                let Some(node) = self.nodes.get(&id) else {
                    break;
                };
                if node.events.contains(EventKind::MouseEnter) {
                    out.push(id);
                }
                cur = node.parent;
            }
            out
        }

        /// Hover the tooltip's strict non-disabled outer ancestor and verify:
        /// - tooltip is absent before `MouseEnter`,
        /// - appears after `MouseEnter` + pump,
        /// - sits above the anchor (`Placement::Top`),
        /// - disappears after `MouseLeave` + pump.
        ///
        /// Returns `(tip_text_rect, tip_bubble_rect)`.
        fn hover_and_assert_tooltip(
            &mut self,
            core: &mut Core<ApproxTextEngine>,
            clock: &Clock,
            target: NodeId,
            expected_tip: &str,
            require_target_disabled: bool,
        ) -> (Rect, Rect) {
            let target_node = self.nodes.get(&target).expect("target node");
            if require_target_disabled {
                assert!(
                    target_node.disabled,
                    "expected target {target:?} to be disabled (tip={expected_tip:?})"
                );
            }
            let anchors = self.mouse_enter_ancestors(target);
            assert!(
                !anchors.is_empty(),
                "no MouseEnter tooltip anchor ancestor for node {target:?} (tip={expected_tip:?})"
            );
            let anchor = anchors[0];
            assert_ne!(
                anchor, target,
                "tooltip MouseEnter anchor must be a strict outer ancestor of {target:?}, not the target itself (tip={expected_tip:?})"
            );
            assert!(
                !self.nodes.get(&anchor).is_some_and(|n| n.disabled),
                "tooltip MouseEnter anchor {anchor:?} must not be disabled (tip={expected_tip:?})"
            );
            assert!(
                !self.has_text(expected_tip),
                "tooltip text {expected_tip:?} must not be visible before MouseEnter"
            );

            let anchor_rect = self.abs_rect(anchor).expect("tooltip anchor frame");
            let mouse = EventPayload::Mouse(nsh_core::MouseEvent::new(
                point(px(4.0), px(4.0)),
                point(px(anchor_rect.0 + 4.0), px(anchor_rect.1 + 4.0)),
                nsh_core::keymap::Modifiers::default(),
                None,
            ));
            let _ = core.component_event(anchor, EventKind::MouseEnter, &mouse);
            // Advance past NSH tooltip hover delay (default 500ms).
            self.pump(core, clock, 45);
            let tip_id = self.find_by_text(expected_tip).unwrap_or_else(|| {
                panic!(
                    "expected tooltip text {expected_tip:?} after hovering outer anchor {anchor:?} of {target:?}; visible texts={:?}",
                    self.nodes
                        .iter()
                        .filter(|&(&id, n)| self.is_attached_visible(id) && !n.text.is_empty())
                        .map(|(_, n)| n.text.as_str())
                        .collect::<Vec<_>>()
                )
            });
            let tip_rect = self.abs_rect(tip_id).expect("tooltip text frame");
            let tip_bubble_id = self
                .nodes
                .get(&tip_id)
                .and_then(|n| n.parent)
                .expect("tooltip bubble parent");
            let tip_bubble_rect = self.abs_rect(tip_bubble_id).expect("tooltip bubble frame");
            assert!(
                tip_rect.1 + tip_rect.3 <= anchor_rect.1 + 1.0,
                "expected Placement::Top tooltip above anchor {anchor_rect:?}, got tip_rect={tip_rect:?} (bubble={tip_bubble_rect:?}, tip={expected_tip:?})"
            );

            let _ = core.component_event(anchor, EventKind::MouseLeave, &mouse);
            self.pump(core, clock, 35);
            assert!(
                !self.has_text(expected_tip),
                "tooltip text {expected_tip:?} remained visible after MouseLeave"
            );
            (tip_rect, tip_bubble_rect)
        }
    }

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

    #[derive(Clone, PartialEq, Props)]
    struct DesktopQueueBarProps {
        #[prop(default)]
        preview: Prop<String>,
        #[prop(default = 64.0)]
        top_pad: Prop<f32>,
    }

    #[component]
    fn DesktopQueueBarProbe(props: DesktopQueueBarProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let preview = props.preview.get_untracked();
        let top_pad = props.top_pad.get_untracked();
        view().size_full().pt(px(top_pad)).child(desktop_queue_bar(
            3,
            preview,
            || false,
            |_| {},
            |_| {},
            |_| {},
        ))
    }

    #[test]
    fn desktop_queue_bar_prevents_long_english_and_cjk_overlap_across_viewports() {
        let previews = [
            "VeryLongUnbrokenEnglishQueuedMessageToVerifyStrictTruncationBeforeActionButtons0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
            "这是一条非常长的中英文混合排队消息用于验证在常规与窄宽视口下尾部省略号严格截断在右侧图标按钮之前绝不遮挡重叠_LongSuffix_1234567890\n第二行内容也应折叠为单行预览",
        ];
        for width in [760.0_f32, 320.0_f32] {
            for raw_preview in previews {
                let normalized = normalize_queue_preview(raw_preview);
                let quoted = format!("\"{normalized}\"");
                let expected_tooltip = bounded_queue_tooltip_preview(&normalized);
                let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_785_153_600));
                let _guard = clock.enter();
                let mut core = Core::new(ApproxTextEngine, size(px(width), px(280.)));
                core.set_environment(nsh_core::element::Environment {
                    os: nsh_core::platform::Os::Linux,
                    idiom: nsh_core::platform::Idiom::Desktop,
                    ..Default::default()
                });
                core.set_components(nsh_base::registry());
                let raw_owned = raw_preview.to_owned();
                core.mount_root(&Root::new::<DesktopQueueBarProbe>(move || {
                    DesktopQueueBarProps {
                        preview: raw_owned.clone().into(),
                        top_pad: 140.0.into(),
                    }
                }));
                let mut mounted = TestMount::default();
                mounted.pump(&mut core, &clock, 12);

                // Must be fully iconified: no text action labels rendered.
                for forbidden in ["Steer", "Edit", "×"] {
                    assert!(
                        !mounted.has_text(forbidden),
                        "forbidden text button {forbidden:?} appeared in desktop Queue Bar"
                    );
                }

                let prefix_id = mounted
                    .find_by_text("Queued (3):")
                    .expect("missing Queued (3): prefix");
                let preview_id = mounted
                    .find_by_text(&quoted)
                    .expect("missing normalized quoted preview text");
                let steer_id = *mounted
                    .find_by_label(&steer_tooltip())
                    .first()
                    .expect("missing Steer icon button");
                let edit_id = *mounted
                    .find_by_label(EDIT_QUEUE_TOOLTIP)
                    .first()
                    .expect("missing Edit icon button");
                let remove_id = *mounted
                    .find_by_label(REMOVE_QUEUE_A11Y)
                    .first()
                    .expect("missing Remove icon button");

                // Sabotage-falsifiable truncation and 4-layer clipping assertions.
                let preview_node = mounted.nodes.get(&preview_id).expect("preview node");
                assert_eq!(
                    preview_node.max_lines,
                    Some(1),
                    "desktop Queue Bar preview must clamp to max_lines=1"
                );
                assert_eq!(
                    preview_node.ellipsize,
                    EllipsizeMode::Tail,
                    "desktop Queue Bar preview must ellipsize at Tail"
                );
                let left_container_id = preview_node
                    .parent
                    .expect("desktop preview left container parent");
                let left_container = mounted
                    .nodes
                    .get(&left_container_id)
                    .expect("left container node");
                assert!(
                    left_container.overflow_hidden,
                    "desktop Queue Bar left preview container must enforce overflow_hidden"
                );
                let queue_bar_id = left_container
                    .parent
                    .expect("desktop Queue Bar outer container parent");
                let queue_bar = mounted
                    .nodes
                    .get(&queue_bar_id)
                    .expect("desktop Queue Bar outer container node");
                assert!(
                    queue_bar.overflow_hidden,
                    "desktop Queue Bar outer container must enforce overflow_hidden"
                );

                let prefix_rect = mounted.abs_rect(prefix_id).expect("prefix rect");
                let preview_rect = mounted.abs_rect(preview_id).expect("preview rect");
                let steer_rect = mounted.abs_rect(steer_id).expect("steer rect");
                let edit_rect = mounted.abs_rect(edit_id).expect("edit rect");
                let remove_rect = mounted.abs_rect(remove_id).expect("remove rect");

                assert!(
                    preview_rect.3 <= 24.0,
                    "desktop preview must remain single-line (<=24px), got {preview_rect:?}"
                );
                assert!(
                    (steer_rect.2 - 24.0).abs() < 0.5 && (steer_rect.3 - 24.0).abs() < 0.5,
                    "Steer button must be 24x24, got {steer_rect:?}"
                );
                assert!(
                    (edit_rect.2 - 24.0).abs() < 0.5 && (edit_rect.3 - 24.0).abs() < 0.5,
                    "Edit button must be 24x24, got {edit_rect:?}"
                );
                assert!(
                    (remove_rect.2 - 24.0).abs() < 0.5 && (remove_rect.3 - 24.0).abs() < 0.5,
                    "Remove button must be 24x24, got {remove_rect:?}"
                );
                assert!(
                    prefix_rect.0 + prefix_rect.2 <= preview_rect.0 + 0.5,
                    "prefix overlaps preview at width={width}: prefix={prefix_rect:?} preview={preview_rect:?}"
                );
                assert!(
                    preview_rect.2 > 0.0,
                    "preview text must have positive width at width={width}: {preview_rect:?}"
                );
                assert!(
                    preview_rect.0 + preview_rect.2 <= steer_rect.0 + 0.5,
                    "preview text overlapped Steer button at width={width}: preview={preview_rect:?} steer={steer_rect:?}"
                );
                assert!(
                    steer_rect.0 + steer_rect.2 <= edit_rect.0 + 0.5
                        && edit_rect.0 + edit_rect.2 <= remove_rect.0 + 0.5,
                    "action buttons overlapped at width={width}: steer={steer_rect:?} edit={edit_rect:?} remove={remove_rect:?}"
                );
                assert!(
                    remove_rect.0 + remove_rect.2 <= width + 0.5,
                    "Remove button escaped viewport width={width}: remove={remove_rect:?}"
                );

                // Hover tooltips for icon buttons and truncated left preview container.
                mounted.hover_and_assert_tooltip(
                    &mut core,
                    &clock,
                    steer_id,
                    &steer_tooltip(),
                    false,
                );
                mounted.hover_and_assert_tooltip(
                    &mut core,
                    &clock,
                    edit_id,
                    EDIT_QUEUE_TOOLTIP,
                    false,
                );
                mounted.hover_and_assert_tooltip(
                    &mut core,
                    &clock,
                    remove_id,
                    REMOVE_QUEUE_TOOLTIP,
                    false,
                );
                mounted.hover_and_assert_tooltip(
                    &mut core,
                    &clock,
                    preview_id,
                    &expected_tooltip,
                    false,
                );
            }
        }

        // Bounded tooltip check: 1,200-char queued text truncates tooltip to <= 400 chars with
        // trailing ellipsis and caps bubble width at <= 421px.
        {
            let long_raw = (0..120)
                .map(|i| format!("token{i:03} "))
                .collect::<String>();
            assert!(long_raw.chars().count() >= 1000);
            let normalized = normalize_queue_preview(&long_raw);
            let expected_tooltip = bounded_queue_tooltip_preview(&normalized);
            assert!(expected_tooltip.chars().count() <= 400);
            assert!(expected_tooltip.ends_with('…'));

            let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_785_153_600));
            let _guard = clock.enter();
            let mut core = Core::new(ApproxTextEngine, size(px(900.), px(420.)));
            core.set_environment(nsh_core::element::Environment {
                os: nsh_core::platform::Os::Linux,
                idiom: nsh_core::platform::Idiom::Desktop,
                ..Default::default()
            });
            core.set_components(nsh_base::registry());
            core.mount_root(&Root::new::<DesktopQueueBarProbe>(move || {
                DesktopQueueBarProps {
                    preview: long_raw.clone().into(),
                    top_pad: 260.0.into(),
                }
            }));
            let mut mounted = TestMount::default();
            mounted.pump(&mut core, &clock, 12);

            let quoted = format!("\"{normalized}\"");
            let preview_id = mounted
                .find_by_text(&quoted)
                .expect("missing 1200-char quoted preview");
            let (_tip_rect, bubble_rect) = mounted.hover_and_assert_tooltip(
                &mut core,
                &clock,
                preview_id,
                &expected_tooltip,
                false,
            );
            assert!(
                bubble_rect.2 <= 421.0,
                "bounded queue preview tooltip width must be <= 421px, got {bubble_rect:?}"
            );
        }

        // Empty preview must disable its tooltip and never mount a blank tooltip bubble.
        {
            let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_785_153_600));
            let _guard = clock.enter();
            let mut core = Core::new(ApproxTextEngine, size(px(640.), px(220.)));
            core.set_environment(nsh_core::element::Environment {
                os: nsh_core::platform::Os::Linux,
                idiom: nsh_core::platform::Idiom::Desktop,
                ..Default::default()
            });
            core.set_components(nsh_base::registry());
            core.mount_root(&Root::new::<DesktopQueueBarProbe>(move || {
                DesktopQueueBarProps {
                    preview: "   \n  ".to_owned().into(),
                    top_pad: 64.0.into(),
                }
            }));
            let mut mounted = TestMount::default();
            mounted.pump(&mut core, &clock, 12);

            let preview_id = mounted
                .find_by_text("\"\"")
                .expect("missing empty quoted preview");
            let before_count = mounted.attached_visible_node_count();
            let anchors = mounted.mouse_enter_ancestors(preview_id);
            assert!(
                !anchors.is_empty(),
                "expected outer container ancestor for empty preview"
            );
            let anchor = anchors[0];
            let anchor_rect = mounted.abs_rect(anchor).expect("empty preview anchor rect");
            let mouse = EventPayload::Mouse(nsh_core::MouseEvent::new(
                point(px(4.0), px(4.0)),
                point(px(anchor_rect.0 + 4.0), px(anchor_rect.1 + 4.0)),
                nsh_core::keymap::Modifiers::default(),
                None,
            ));
            let _ = core.component_event(anchor, EventKind::MouseEnter, &mouse);
            mounted.pump(&mut core, &clock, 45);
            let after_count = mounted.attached_visible_node_count();
            assert_eq!(
                after_count, before_count,
                "empty preview must not mount a blank tooltip bubble (before={before_count}, after={after_count})"
            );
        }
    }

    #[component]
    fn DesktopActionsProbe() -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        view()
            .size_full()
            .pt(px(64.))
            .px_4()
            .pb_4()
            .gap(px(48.))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(desktop_send_button(false, || true, |_| {}))
                    .child(desktop_send_button(true, || true, |_| {}))
                    .child(desktop_queue_button(|| true, |_| {}))
                    .child(desktop_stop_button(|| true, |_| {})),
            )
            .child(desktop_queue_bar(
                1,
                "Queued follow-up".to_owned(),
                || true,
                |_| {},
                |_| {},
                |_| {},
            ))
    }

    #[test]
    fn desktop_composer_action_buttons_expose_tooltips_even_when_disabled() {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_785_153_600));
        let _guard = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(480.), px(240.)));
        core.set_environment(nsh_core::element::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        });
        core.set_components(nsh_base::registry());
        core.mount_root(&Root::of::<DesktopActionsProbe>());
        let mut mounted = TestMount::default();
        mounted.pump(&mut core, &clock, 12);

        // No residual text labels inside icon-only buttons.
        for forbidden in ["Send", "Add Note", "Queue", "Steer", "Stop"] {
            assert!(
                !mounted.has_text(forbidden),
                "icon-only composer action rendered text label {forbidden:?}"
            );
        }

        let send_tip = send_tooltip(false);
        let note_tip = send_tooltip(true);
        let queue_tip = queue_tooltip();
        let steer_tip = steer_tooltip();

        // All 5 desktop icon buttons in disabled state: Send, Add Note, Queue, Stop, Queue Bar Steer.
        let cases: [(&str, f32); 5] = [
            (&send_tip, 28.0),
            (&note_tip, 28.0),
            (&queue_tip, 28.0),
            (STOP_TOOLTIP, 28.0),
            (&steer_tip, 24.0),
        ];
        for (expected, expected_size) in cases {
            let btn_id = *mounted
                .find_by_label(expected)
                .first()
                .unwrap_or_else(|| panic!("missing button with accessibility label {expected:?}"));
            let rect = mounted.abs_rect(btn_id).expect("button frame");
            assert!(
                (rect.2 - expected_size).abs() < 0.5 && (rect.3 - expected_size).abs() < 0.5,
                "composer action button {expected:?} must be {expected_size}x{expected_size}, got {rect:?}"
            );
            mounted.hover_and_assert_tooltip(&mut core, &clock, btn_id, expected, true);
        }
    }

    #[derive(Clone, PartialEq, Props)]
    struct MobileQueueBarProps {
        #[prop(default)]
        preview: Prop<String>,
    }

    #[component]
    fn MobileQueueBarProbe(props: MobileQueueBarProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let preview = props.preview.get_untracked();
        // Intentionally omit `flex_shrink_0` on the caller pill to verify `mobile_queue_bar`
        // enforces non-shrinking layout internally.
        let pill = view()
            .px_1p5()
            .py_0p5()
            .rounded_full()
            .bg(SELECTED)
            .child(text("Queued (2)").text_size(px(11.)).text_color(ACCENT));
        view()
            .size_full()
            .child(mobile_queue_bar(pill, preview, || true, |_| {}, |_| {}))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .child(mobile_queue_button(|| false, |_| {}))
                    .child(mobile_stop_button(|_| {}))
                    .child(mobile_send_button("Send", || true, |_| {})),
            )
    }

    #[test]
    fn mobile_queue_bar_and_buttons_prevent_long_text_overlap_on_narrow_viewport() {
        let previews = [
            "LongMobileEnglishQueuedMessageWithoutSpacesThatMustTruncateStrictlyBeforeIcons0123456789ABCDEF",
            "移动端超长中文队列预览文本验证在320像素极窄视口下严格截断在右侧闪电与关闭图标之前绝不重叠",
        ];
        for width in [375.0_f32, 320.0_f32] {
            for raw_preview in previews {
                let normalized = normalize_queue_preview(raw_preview);
                let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_785_153_600));
                let _guard = clock.enter();
                let mut core = Core::new(ApproxTextEngine, size(px(width), px(240.)));
                core.set_components(nsh_base::registry());
                let raw_owned = raw_preview.to_owned();
                core.mount_root(&Root::new::<MobileQueueBarProbe>(move || {
                    MobileQueueBarProps {
                        preview: raw_owned.clone().into(),
                    }
                }));
                let mut mounted = TestMount::default();
                mounted.pump(&mut core, &clock, 12);

                for forbidden in ["Steer", "Queue"] {
                    assert!(
                        !mounted.has_text(forbidden),
                        "forbidden text button {forbidden:?} appeared in mobile composer"
                    );
                }

                let preview_id = mounted
                    .find_by_text(&normalized)
                    .expect("missing mobile preview text");
                let steer_id = *mounted
                    .find_by_label("Steer now")
                    .first()
                    .expect("missing mobile Steer icon button");
                let remove_id = *mounted
                    .find_by_label(REMOVE_QUEUE_A11Y)
                    .first()
                    .expect("missing mobile Remove icon button");
                let queue_btn_id = *mounted
                    .find_by_label("Queue")
                    .first()
                    .expect("missing mobile Queue icon button");
                let stop_btn_id = *mounted
                    .find_by_label(STOP_TOOLTIP)
                    .first()
                    .expect("missing mobile Stop icon button");

                // Verify mobile Steer disabled propagation and 4-layer truncation/clipping.
                assert!(
                    mounted.nodes.get(&steer_id).is_some_and(|n| n.disabled),
                    "mobile Steer button must propagate steer_disabled state"
                );
                let preview_node = mounted.nodes.get(&preview_id).expect("mobile preview node");
                assert_eq!(
                    preview_node.max_lines,
                    Some(1),
                    "mobile Queue Bar preview must clamp to max_lines=1"
                );
                assert_eq!(
                    preview_node.ellipsize,
                    EllipsizeMode::Tail,
                    "mobile Queue Bar preview must ellipsize at Tail"
                );
                let left_container_id = preview_node
                    .parent
                    .expect("mobile preview left container parent");
                let left_container = mounted
                    .nodes
                    .get(&left_container_id)
                    .expect("mobile left container node");
                assert!(
                    left_container.overflow_hidden,
                    "mobile Queue Bar left preview container must enforce overflow_hidden"
                );
                let queue_bar_id = left_container
                    .parent
                    .expect("mobile Queue Bar outer container parent");
                let queue_bar = mounted
                    .nodes
                    .get(&queue_bar_id)
                    .expect("mobile Queue Bar outer container node");
                assert!(
                    queue_bar.overflow_hidden,
                    "mobile Queue Bar outer container must enforce overflow_hidden"
                );

                let preview_rect = mounted.abs_rect(preview_id).expect("preview rect");
                let steer_rect = mounted.abs_rect(steer_id).expect("steer rect");
                let remove_rect = mounted.abs_rect(remove_id).expect("remove rect");
                let queue_rect = mounted.abs_rect(queue_btn_id).expect("queue rect");
                let stop_rect = mounted.abs_rect(stop_btn_id).expect("stop rect");

                assert!(
                    preview_rect.3 <= 24.0,
                    "mobile preview must remain single-line (<=24px), got {preview_rect:?}"
                );
                assert!(
                    (steer_rect.2 - 44.0).abs() < 0.5 && (steer_rect.3 - 44.0).abs() < 0.5,
                    "mobile Steer button must be 44x44, got {steer_rect:?}"
                );
                assert!(
                    (remove_rect.2 - 44.0).abs() < 0.5 && (remove_rect.3 - 44.0).abs() < 0.5,
                    "mobile Remove button must be 44x44, got {remove_rect:?}"
                );
                assert!(
                    (queue_rect.2 - 44.0).abs() < 0.5 && (queue_rect.3 - 44.0).abs() < 0.5,
                    "mobile Queue button must be 44x44, got {queue_rect:?}"
                );
                assert!(
                    (stop_rect.2 - 44.0).abs() < 0.5 && (stop_rect.3 - 44.0).abs() < 0.5,
                    "mobile Stop button must be 44x44, got {stop_rect:?}"
                );
                assert!(
                    preview_rect.2 > 0.0 && preview_rect.0 + preview_rect.2 <= steer_rect.0 + 0.5,
                    "mobile preview overlapped Steer button at width={width}: preview={preview_rect:?} steer={steer_rect:?}"
                );
                assert!(
                    steer_rect.0 + steer_rect.2 <= remove_rect.0 + 0.5
                        && remove_rect.0 + remove_rect.2 <= width + 0.5,
                    "mobile queue buttons overlapped or overflowed width={width}: steer={steer_rect:?} remove={remove_rect:?}"
                );
            }
        }
    }
}
