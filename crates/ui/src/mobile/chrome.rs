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
    element::{PanEvent, Spring},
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

/// Triggers a native mobile haptic pulse when running on iOS.
pub(crate) fn trigger_haptic(kind: Haptic) {
    if is_mobile_os() {
        haptic(kind);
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
    let color = Hsla::from(rgba(0x0000_0099));
    AdaptiveColor {
        light: color,
        dark: color,
    }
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

/// Native-thread horizontal swipeable row for Inbox triage (swipe left = Done, swipe right = Defer).
/// Uses NSH's `PanActivation::horizontal` + `pan_values` + `bind_translate_x` so vertical scrolling
/// stays completely uninterrupted and horizontal drags track at 60/120fps on the UI thread.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn swipe_row(
    content: impl IntoElement,
    left_label: &'static str,
    left_icon: Icon,
    left_tone: Tone,
    on_swipe_right: Option<Rc<dyn Fn()>>,
    right_label: &'static str,
    right_icon: Icon,
    right_tone: Tone,
    on_swipe_left: Option<Rc<dyn Fn()>>,
) -> View {
    let has_right = on_swipe_right.is_some();
    let has_left = on_swipe_left.is_some();
    if !has_right && !has_left {
        return view().w_full().child(content);
    }

    let tx = animated_value(0.0_f32);
    let (left_bg, left_fg) = tone_colors(left_tone);
    let (right_bg, right_fg) = tone_colors(right_tone);

    let activation = match (has_right, has_left) {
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

    let mut backdrop = view()
        .absolute()
        .inset_0()
        .flex_row()
        .items_center()
        .justify_between()
        .pointer_events(PointerEvents::None);

    backdrop = backdrop.child(if has_right {
        view()
            .h_full()
            .flex_1()
            .px_4()
            .bg(left_bg)
            .flex_row()
            .items_center()
            .justify_start()
            .gap_2()
            .child(icon_tinted(left_icon, left_fg).w(px(16.)).h(px(16.)))
            .child(
                text(left_label)
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(left_fg),
            )
    } else {
        view().h_full().flex_1().bg(BACKGROUND)
    });

    backdrop = backdrop.child(if has_left {
        view()
            .h_full()
            .flex_1()
            .px_4()
            .bg(right_bg)
            .flex_row()
            .items_center()
            .justify_end()
            .gap_2()
            .child(
                text(right_label)
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(right_fg),
            )
            .child(icon_tinted(right_icon, right_fg).w(px(16.)).h(px(16.)))
    } else {
        view().h_full().flex_1().bg(BACKGROUND)
    });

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
        .rounded(px(8.))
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
    let (bg, border, fg) = button_colors(variant);
    press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .w_full()
        .h(px(MOBILE_BTN_H))
        .px_4()
        .rounded(px(12.))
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
        .rounded(px(11.))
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
        .rounded(px(12.))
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
    let (bg, fg) = tone_colors(tone);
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
                .rounded(px(14.))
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

/// Rounded inset offline/sync alert card shown inside mobile scroll content when relevant.
/// Renders `view().hidden()` (`display: none`) when idle so flex `gap` reserves zero height.
pub(crate) fn offline_sync_banner(
    ui: Ui,
    state: MobileState,
    scope_host_id: Option<String>,
) -> impl IntoElement {
    offline_sync_banner_inner(ui, state, scope_host_id, false)
}

/// Edge-inset variant (`px_4 pt_2`) for containers without horizontal padding (such as `Board`).
pub(crate) fn offline_sync_banner_inset(
    ui: Ui,
    state: MobileState,
    scope_host_id: Option<String>,
) -> impl IntoElement {
    offline_sync_banner_inner(ui, state, scope_host_id, true)
}

fn offline_sync_banner_inner(
    ui: Ui,
    state: MobileState,
    scope_host_id: Option<String>,
    with_outer_padding: bool,
) -> impl IntoElement {
    #[derive(Clone, PartialEq, Eq)]
    struct BannerModel {
        kind: u8, // 0 = hidden, 1 = offline, 2 = conflict, 3 = pending
        text: String,
        suffix: String,
        cta: &'static str,
        open_sync: bool,
        host_id: Option<String>,
        offline_live: Option<(HostConnectionState, Option<u64>)>,
    }

    let model = computed(move || {
        let hosts = mobile_hosts(ui);
        let scoped: Vec<HostSummary> = match &scope_host_id {
            Some(hid) => hosts.into_iter().filter(|h| &h.id == hid).collect(),
            None => hosts,
        };
        let offline_hosts: Vec<&HostSummary> =
            scoped.iter().filter(|h| !h.is_connected()).collect();
        let pending_total: usize = scoped.iter().map(|h| h.pending_mutations).sum();
        let conflict_total: usize = scoped.iter().map(|h| h.sync_conflicts).sum();

        if conflict_total > 0 {
            BannerModel {
                kind: 2,
                text: format!(
                    "{conflict_total} sync issue{} need attention",
                    if conflict_total == 1 { "" } else { "s" }
                ),
                suffix: String::new(),
                cta: "Resolve",
                open_sync: true,
                host_id: None,
                offline_live: None,
            }
        } else if !offline_hosts.is_empty() {
            let names = offline_hosts
                .iter()
                .map(|h| h.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let suffix = if pending_total > 0 {
                format!(" · {pending_total} change(s) queued")
            } else {
                " · showing cached data".to_owned()
            };
            let offline_live = if offline_hosts.len() == 1 {
                Some((
                    offline_hosts[0].connection.clone(),
                    offline_hosts[0].next_retry_at,
                ))
            } else {
                offline_hosts
                    .iter()
                    .filter_map(|h| h.next_retry_at.map(|ts| (ts, h)))
                    .min_by_key(|(ts, _)| *ts)
                    .map(|(_, h)| (h.connection.clone(), h.next_retry_at))
                    .or_else(|| {
                        offline_hosts
                            .iter()
                            .find(|h| {
                                matches!(
                                    h.connection,
                                    HostConnectionState::Connecting
                                        | HostConnectionState::Reconnecting { .. }
                                )
                            })
                            .map(|h| (h.connection.clone(), h.next_retry_at))
                    })
            };
            BannerModel {
                kind: 1,
                text: names,
                suffix,
                cta: "Retry",
                open_sync: false,
                host_id: (offline_hosts.len() == 1).then(|| offline_hosts[0].id.clone()),
                offline_live,
            }
        } else if pending_total > 0 {
            BannerModel {
                kind: 3,
                text: format!("Syncing {pending_total} pending change(s)…"),
                suffix: String::new(),
                cta: "Queue",
                open_sync: true,
                host_id: None,
                offline_live: None,
            }
        } else {
            BannerModel {
                kind: 0,
                text: String::new(),
                suffix: String::new(),
                cta: "",
                open_sync: false,
                host_id: None,
                offline_live: None,
            }
        }
    });

    dynamic(move || {
        let m = model.get();
        if m.kind == 0 {
            return view().hidden();
        }
        let tone = match m.kind {
            2 | 1 => Tone::Attention,
            _ => Tone::Info,
        };
        let (bg, fg) = tone_colors(tone);
        let open_sync = m.open_sync;
        let host_id = m.host_id;
        let banner_label: AnyElement = if m.kind == 1 {
            if let Some((conn, next_retry_at)) = m.offline_live {
                let live_status = crate::hosts::live_offline_status_text(ui, conn, next_retry_at);
                let names = m.text;
                let suffix = m.suffix;
                text(move || {
                    let st = live_status();
                    format!("{names} · {st}{suffix}")
                })
                .text_size(px(13.5))
                .line_height(px(18.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .flex_1()
                .min_w(px(0.))
                .into_element()
            } else {
                text(format!("Offline ({}){}", m.text, m.suffix))
                    .text_size(px(13.5))
                    .line_height(px(18.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg)
                    .flex_1()
                    .min_w(px(0.))
                    .into_element()
            }
        } else {
            text(m.text)
                .text_size(px(13.5))
                .line_height(px(18.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .flex_1()
                .min_w(px(0.))
                .into_element()
        };
        let card = view()
            .w_full()
            .rounded(px(10.))
            .px_3p5()
            .py_2p5()
            .bg(bg)
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2p5()
            .child(banner_label)
            .child(
                press_target()
                    .min_h(px(44.))
                    .min_w(px(44.))
                    .px_3()
                    .rounded(px(8.))
                    .bg(SURFACE)
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.75))
                    .child(
                        text(m.cta)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if open_sync {
                            state.open_sheet(MobileSheet::SyncConflicts);
                        } else {
                            crate::hosts::reconnect_host(ui, host_id.clone());
                        }
                    }),
            );

        if with_outer_padding {
            view().w_full().flex_shrink_0().px_4().pt_2().child(card)
        } else {
            card
        }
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
            let badge_val = (count > 0).then(|| count.to_string());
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
            .h(px(50.))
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
                        .active(|s| s.opacity(0.65).scale(0.95))
                        .accessibility_label(Some(SharedString::from(title)))
                        .child(
                            view()
                                .relative()
                                .w(px(48.))
                                .h(px(24.))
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
                                                .top(px(0.))
                                                .right(px(4.))
                                                .min_w(px(16.))
                                                .h(px(16.))
                                                .px_1()
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(ACCENT)
                                                .items_center()
                                                .justify_center()
                                                .pointer_events(PointerEvents::None)
                                                .child(
                                                    text(move || chats_badge().to_string())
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
                        .on_press(move |_: &()| on_sel(t))
                }
            }));

        #[allow(unused_mut)]
        let mut bar = view()
            .app_class("canban-mobile-tab-bar")
            .label("Mobile tab bar")
            .w_full()
            .flex_col()
            .flex_shrink_0()
            .border_t_1()
            .border_color(BORDER)
            .bg(SURFACE)
            .child(row);
        #[cfg(target_arch = "wasm32")]
        {
            bar = bar.child(view().w_full().flex_shrink_0().h(move || {
                px(if keyboard_height().0 > 0.0 {
                    0.0
                } else {
                    (safe_area().bottom.0 - 14.0).max(0.0)
                })
            }));
        }
        bar
    };

    #[cfg(target_arch = "wasm32")]
    {
        view()
            .w_full()
            .style_when(hidden, |s| {
                s.invisible().pointer_events(PointerEvents::None)
            })
            .child(build_bar())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        view().child(when(move || !hidden(), build_bar))
    }
}

/// Tactile segmented control shared across iOS, Android, and Gallery.
pub(crate) fn mobile_segmented_control(
    titles: &'static [&'static str],
    selected_index: impl Fn() -> usize + Copy + 'static,
    on_select: impl Fn(usize) + Copy + 'static,
) -> View {
    view()
        .w_full()
        .min_h(px(48.))
        .p_0p5()
        .rounded(px(10.))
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
                .h_full()
                .accessibility_label(format!("Show {title}"))
                .rounded(px(8.))
                .items_center()
                .justify_center()
                .bg(move || {
                    if active() {
                        SURFACE.resolve()
                    } else {
                        CLEAR.resolve()
                    }
                })
                .active(|s| s.opacity(0.72).scale(0.97))
                .child(
                    text(*title)
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || {
                            if active() {
                                TEXT.resolve()
                            } else {
                                MUTED.resolve()
                            }
                        }),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    on_select(idx);
                })
        }))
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
                    .style_when(checked, |s| s.justify_end())
                    .style_when(move || !checked(), |s| s.justify_start())
                    .child(
                        view()
                            .w(px(20.))
                            .h(px(20.))
                            .rounded_full()
                            .bg(ON_ACCENT)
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
    let header_bar = view()
        .w_full()
        .flex_shrink_0()
        .relative()
        .app_class("canban-mobile-sheet-header")
        .label("Mobile sheet header")
        .min_h(px(56.))
        .px_4()
        .pt_3()
        .pb_2()
        .border_b_1()
        .border_color(BORDER)
        .bg(SURFACE)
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

    let panel_body = view()
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(header_bar)
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.))
                .child(view().w_full().p_4().gap_4().pb(px(40.)).child(body)),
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
                        .bg(BACKGROUND)
                        .child(panel_body),
                ),
        );
    }

    let on_backdrop = on_close.clone();
    let sheet_overlay = view()
        .size_full()
        .flex_col()
        .justify_end()
        .app_class("canban-mobile-sheet-backdrop")
        .label("Mobile sheet backdrop")
        .bg(modal_scrim())
        .on_press(move |_: &PressEvent| on_backdrop())
        .child(
            view()
                .w_full()
                .flex_col()
                .app_class("canban-mobile-sheet")
                .label("Mobile sheet")
                .h(px(if medium_default { 460. } else { 680. }))
                .max_h(Percentage(0.94))
                .min_h(px(0.))
                .flex_shrink(1.)
                .rounded_t(px(18.))
                .border_t_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .overflow_hidden()
                .on_press(|_: &PressEvent| {})
                .child(
                    view()
                        .w_full()
                        .py_2()
                        .items_center()
                        .flex_shrink_0()
                        .app_class("canban-mobile-sheet-header")
                        .label("Mobile sheet header")
                        .child(
                            view()
                                .w(px(36.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(MUTED)
                                .opacity(0.45),
                        ),
                )
                .child(panel_body),
        );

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
pub(crate) fn host_connection_status(summary: &HostSummary) -> (String, Tone) {
    if summary.is_local {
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
