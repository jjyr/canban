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
use std::collections::BTreeSet;

pub const STOP_TOOLTIP: &str = "Stop";
pub const EDIT_QUEUE_TOOLTIP: &str = "Edit (↑)";
pub const REMOVE_QUEUE_TOOLTIP: &str = "Remove";
pub const REMOVE_QUEUE_A11Y: &str = "Remove queued message";

/// Trigger kind detected at the active trailing token of a composer input (`/`, `#`, `@`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerTriggerKind {
    Slash,
    Task,
    Agent,
}

/// Active composer completion trigger span and query text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerTrigger {
    pub kind: ComposerTriggerKind,
    pub start_byte: usize,
    pub end_byte: usize,
    pub query: String,
}

/// Detect a trailing `/command`, `#task`, or `@agent` trigger token at the end of `text`.
pub fn detect_composer_trigger(text: &str) -> Option<ComposerTrigger> {
    let token_start_byte = text
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    let token = &text[token_start_byte..];
    let (kind, query) = if let Some(q) = token.strip_prefix('/') {
        (ComposerTriggerKind::Slash, q)
    } else if let Some(q) = token.strip_prefix('#') {
        (ComposerTriggerKind::Task, q)
    } else {
        let q = token.strip_prefix('@')?;
        (ComposerTriggerKind::Agent, q)
    };
    Some(ComposerTrigger {
        kind,
        start_byte: token_start_byte,
        end_byte: text.len(),
        query: query.to_owned(),
    })
}

/// Replace `trigger`'s byte span with `{prefix}{value}` (appending a trailing space when needed).
pub fn apply_composer_completion(
    text: &str,
    trigger: &ComposerTrigger,
    prefix: char,
    value: &str,
) -> String {
    let mut start = trigger.start_byte.min(text.len());
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = trigger.end_byte.clamp(start, text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    let after = &text[end..];
    let mut out = String::with_capacity(text.len() + value.len() + 2);
    out.push_str(&text[..start]);
    out.push(prefix);
    out.push_str(value);
    if !after.starts_with(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str(after);
    out
}

/// Task (`#number`) completion candidate for composer popovers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerTaskCandidate {
    pub number: u64,
    pub title: String,
    pub stage: String,
}

/// Agent (`@handle`) completion candidate for composer popovers (enabled bots + installed runtimes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerAgentCandidate {
    pub handle: String,
    pub label: String,
    pub tag: &'static str,
}

/// Collect ranked `#task` candidates matching `query` within the active project/host scope.
pub fn collect_task_candidates(
    ui: crate::presenter::Ui,
    scope_id: Option<&str>,
    host_id: &str,
    query: &str,
    limit: usize,
) -> Vec<ComposerTaskCandidate> {
    use crate::chats::state::{is_global_project, strip_host_prefix};
    if limit == 0 {
        return Vec::new();
    }
    let needle = query.trim().trim_start_matches('#').to_ascii_lowercase();
    let preferred_project = scope_id
        .map(str::trim)
        .filter(|pid| !pid.is_empty() && !is_global_project(pid))
        .map(ToOwned::to_owned)
        .or_else(|| {
            let sel = ui.project.get_untracked();
            let trimmed = sel.trim();
            (!trimmed.is_empty() && !is_global_project(trimmed)).then(|| trimmed.to_owned())
        });
    ui.snapshot.with_untracked(|s| {
        let mut ranked: Vec<(u8, bool, u64, ComposerTaskCandidate)> = s
            .cards
            .iter()
            .filter(|c| c.archived_at.is_none())
            .filter(|c| {
                if let Some(ref pref) = preferred_project {
                    c.project_id == *pref
                        || (s.host_of(&c.project_id) == host_id
                            && strip_host_prefix(&c.project_id) == strip_host_prefix(pref))
                } else {
                    host_id.is_empty() || s.host_of(&c.project_id) == host_id
                }
            })
            .filter_map(|c| {
                let num_str = c.number.to_string();
                let title_lower = c.title.to_ascii_lowercase();
                let rank = if needle.is_empty() || num_str == needle {
                    0
                } else if num_str.starts_with(&needle) {
                    1
                } else if title_lower.starts_with(&needle) {
                    2
                } else if title_lower.contains(&needle) {
                    3
                } else {
                    return None;
                };
                let is_done = c.stage.eq_ignore_ascii_case("done");
                Some((
                    rank,
                    is_done,
                    c.number,
                    ComposerTaskCandidate {
                        number: c.number,
                        title: c.title.clone(),
                        stage: c.stage.clone(),
                    },
                ))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        ranked.into_iter().take(limit).map(|x| x.3).collect()
    })
}

/// Collect ranked `@agent` candidates (enabled bots + installed ACP runtimes) for `host_id`.
pub fn collect_agent_candidates(
    ui: crate::presenter::Ui,
    host_id: &str,
    query: &str,
    limit: usize,
) -> Vec<ComposerAgentCandidate> {
    if limit == 0 {
        return Vec::new();
    }
    let needle = query.trim().trim_start_matches('@').to_ascii_lowercase();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut raw: Vec<ComposerAgentCandidate> = Vec::new();

    ui.snapshot.with_untracked(|s| {
        for bot in &s.bots {
            if !bot.enabled {
                continue;
            }
            if !host_id.is_empty() && s.host_of(&bot.id) != host_id {
                continue;
            }
            let display = crate::chats::state::bot_display_name(bot);
            let handle = if !bot.slug.trim().is_empty() {
                bot.slug.trim().to_owned()
            } else {
                display
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
            };
            if handle.is_empty() {
                continue;
            }
            let key = handle.to_ascii_lowercase();
            if seen.insert(key) {
                raw.push(ComposerAgentCandidate {
                    handle,
                    label: display,
                    tag: "bot",
                });
            }
        }
    });

    let host_runtimes = ui
        .chats
        .acp_runtimes_by_host
        .with_untracked(|map| map.get(host_id).cloned())
        .unwrap_or_else(|| ui.chats.acp_runtimes.get_untracked());
    for rt in host_runtimes.runtimes {
        if !rt.installed {
            continue;
        }
        let handle = rt.id.trim().to_owned();
        if handle.is_empty() {
            continue;
        }
        let key = handle.to_ascii_lowercase();
        if seen.insert(key) {
            let label = if rt.name.trim().is_empty() {
                handle.clone()
            } else {
                rt.name.trim().to_owned()
            };
            raw.push(ComposerAgentCandidate {
                handle,
                label,
                tag: "runtime",
            });
        }
    }

    let mut ranked: Vec<(u8, String, ComposerAgentCandidate)> = raw
        .into_iter()
        .filter_map(|cand| {
            let h_lower = cand.handle.to_ascii_lowercase();
            let l_lower = cand.label.to_ascii_lowercase();
            let rank = if needle.is_empty() || h_lower == needle {
                0
            } else if h_lower.starts_with(&needle) {
                1
            } else if l_lower.starts_with(&needle) {
                2
            } else if h_lower.contains(&needle) || l_lower.contains(&needle) {
                3
            } else {
                return None;
            };
            Some((rank, h_lower, cand))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().take(limit).map(|x| x.2).collect()
}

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
        .rounded(px(RADIUS))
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

/// Desktop `28×28` circular tinted Steer (`Icon::Zap`) icon button shown while streaming.
#[cfg(not(target_arch = "wasm32"))]
pub fn desktop_steer_button(
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn(&()) + 'static,
) -> View {
    let tip = steer_tooltip();
    let a11y = tip.clone();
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
                .bg(SELECTED)
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.6))
                .disabled_style(|s| s.opacity(0.4))
                .accessibility_label(a11y)
                .disabled(disabled)
                .on_press(on_press)
                .child(icon_tinted(Icon::Zap, ACCENT).w(px(14.)).h(px(14.))),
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
                        .rounded(px(RADIUS_SM))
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
                                .rounded(px(RADIUS_MD))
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
                                .rounded(px(RADIUS_SM))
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
                                .rounded(px(RADIUS_SM))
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

/// Mobile anti-overflow Queue Bar with `44×44` icon-only `Steer (⚡)` and `Remove (×)` buttons.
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
                        .rounded(px(RADIUS))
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
                        .rounded(px(RADIUS))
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
