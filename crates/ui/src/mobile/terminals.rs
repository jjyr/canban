//! Mobile `Terminals` tab (`Card Agents` / `Worktrees` / `Shells` hairline list with Agent brand icons,
//! plain-shell command status, Interrupt/Close actions, and lightweight Shell creation Sheet)
//! and pushed full-screen `Terminal` route.
use super::{
    CardSegment, MobileState,
    chrome::{
        confirm_destructive, empty_state, ios_header_reconnect_item, is_ios, mobile_button,
        mobile_header_reconnect_indicator, mobile_title, section_header, trigger_haptic,
    },
    mobile_hosts,
};
use crate::{presenter::*, terminals::Entry};
use canban_terminal::{FocusRequest, LiveBinding, TerminalView};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{
    Haptic,
    element::{desktop::MenuItem, header::HeaderItem},
    prelude::*,
};
use serde_json::json;

fn interrupt_terminal(ui: Ui, terminal_id: String) {
    trigger_haptic(Haptic::Selection);
    if !crate::backend::is_connected() {
        ui.notify("Sent Ctrl+C");
        return;
    }
    dispatch(
        ui,
        "terminal.interrupt",
        json!({ "terminal_id": terminal_id }),
    );
}

fn close_terminal_confirmed(
    ui: Ui,
    terminal_id: String,
    title: String,
    on_closed: Option<std::rc::Rc<dyn Fn()>>,
) {
    let tid = terminal_id;
    confirm_destructive(
        ui,
        format!("Close {title}?"),
        "Terminate this terminal process.",
        "Close",
        move || {
            let Some(ctx) = crate::terminals::begin_optimistic_close(ui, &tid) else {
                return;
            };
            if let Some(cb) = &on_closed {
                cb();
            }
            dispatch_complete(
                ui,
                "terminal.close",
                json!({ "terminal_id": tid }),
                move |res| {
                    if let Err(ref err) = res {
                        ui.notify_error(format!("Failed to close terminal: {err}"));
                    }
                    crate::terminals::finish_optimistic_close(ui, &ctx, res);
                },
            );
        },
    );
}

pub(super) fn live_terminal(
    ui: Ui,
    entry: Memo<Option<Entry>>,
    host_offline: Memo<bool>,
    focus: impl Fn() -> FocusRequest + 'static,
) -> TerminalView {
    let target = computed(move || {
        entry.with(|entry| {
            let target = entry.as_ref()?.live_binding_target()?;
            Some((target.host_id, target.core_id, target.terminal))
        })
    });
    let read_only = computed(move || {
        entry.with(|entry| {
            entry.as_ref().is_none_or(|entry| {
                entry.ended() || entry.binding().is_none_or(|b| b["read_only"] == true)
            })
        })
    });
    TerminalView::live(
        move || {
            let (host_id, core_id, terminal) = target.get()?;
            Some(LiveBinding {
                session_epoch: crate::terminals::host_connect_epoch(ui, &host_id),
                config: crate::config_for_host(&host_id),
                transport: crate::backend::terminal_transport(&host_id),
                host_id,
                core_id,
                terminal,
            })
        },
        crate::utilities::terminal_theme,
        move || crate::utilities::terminal_font(ui),
        focus,
    )
    .read_only(move || read_only.get() || host_offline.get())
}

pub(crate) fn pushed_page(ui: Ui, state: MobileState, terminal_id: String) -> impl IntoElement {
    let tid_lookup = terminal_id.clone();
    let entry_memo = computed(move || {
        ui.terminals
            .entries
            .with(|rows| rows.iter().find(|e| e.saved.id == tid_lookup).cloned())
    });
    let host_offline = computed(move || {
        let Some(entry) = entry_memo.get() else {
            return false;
        };
        ui.snapshot.with(|s| s.is_host_offline(&entry.host_id))
    });
    let title_fn = move || {
        entry_memo
            .get()
            .map(|e| e.title())
            .unwrap_or_else(|| "Terminal".to_owned())
    };

    let tid_ios = terminal_id.clone();
    let tid_gal = terminal_id.clone();

    let desktop_header = view()
        .w_full()
        .h(px(52.))
        .px_3()
        .border_b_1()
        .border_color(BORDER)
        .bg(BACKGROUND)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            press_target()
                .min_h(px(44.))
                .min_w(px(44.))
                .px_2()
                .flex_row()
                .items_center()
                .gap_1()
                .child(icon_tinted(Icon::Back, ACCENT).w(px(18.)).h(px(18.)))
                .child(
                    text("Back")
                        .text_size(px(15.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ACCENT),
                )
                .on_press(move |_: &()| {
                    state.terminal_fullscreen.set(false);
                    state.pop();
                }),
        )
        .child(mobile_title(title_fn).truncate().flex_1().min_w(px(0.)))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(mobile_header_reconnect_indicator(ui, state, None))
                        .child(
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded(px(RADIUS))
                                .items_center()
                                .justify_center()
                                .accessibility_label(Some(SharedString::from("Interrupt")))
                                .child(
                                    icon_tinted(Icon::CirclePause, ATTENTION)
                                        .w(px(16.))
                                        .h(px(16.)),
                                )
                                .on_press(move |_: &()| interrupt_terminal(ui, tid_gal.clone())),
                        ),
                )
                .child(
                    press_target()
                        .w(px(44.))
                        .h(px(44.))
                        .rounded(px(RADIUS))
                        .items_center()
                        .justify_center()
                        .child(dynamic(move || {
                            icon_tinted(
                                if state.terminal_fullscreen.get() {
                                    Icon::Collapse
                                } else {
                                    Icon::Expand
                                },
                                ACCENT,
                            )
                            .w(px(16.))
                            .h(px(16.))
                        }))
                        .on_press(move |_: &()| state.terminal_fullscreen.update(|f| *f = !*f)),
                ),
        );

    let mut page = nav_page()
        .key(format!("mobile-term:{terminal_id}"))
        .title(title_fn)
        .header_large_title(false)
        .header_shadow_visible(false)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .hides_bottom_bar_when_pushed(true)
        .header_visible(move || !state.terminal_fullscreen.get())
        .on_dismiss(move |_: &()| {
            state.terminal_fullscreen.set(false);
            state.pop();
        });

    if is_ios() {
        page = page.header_right_items(move || {
            let entry = entry_memo.get_untracked();
            let card_id = entry
                .as_ref()
                .and_then(|e| e.card.as_ref().map(|c| c.id.clone()));
            let close_title = entry
                .as_ref()
                .map(Entry::title)
                .unwrap_or_else(|| "Terminal".to_owned());
            let tid_int = tid_ios.clone();
            let tid_cls = tid_ios.clone();

            let mut menu_items = Vec::new();
            if let Some(cid) = card_id {
                menu_items.push(MenuItem::new("Open Task").symbol("doc.text").on_select(
                    move || {
                        trigger_haptic(Haptic::Selection);
                        state.push_card(cid.clone(), CardSegment::Conversation);
                    },
                ));
            }
            menu_items.push(
                MenuItem::new("Interrupt (^C)")
                    .symbol("stop.circle")
                    .on_select(move || interrupt_terminal(ui, tid_int.clone())),
            );
            menu_items.push(MenuItem::separator());
            menu_items.push(
                MenuItem::new("Close Terminal")
                    .symbol("xmark.circle")
                    .on_select(move || {
                        close_terminal_confirmed(
                            ui,
                            tid_cls.clone(),
                            close_title.clone(),
                            Some(std::rc::Rc::new(move || state.pop())),
                        );
                    }),
            );

            let mut header_items = vec![
                HeaderItem::symbol(if state.terminal_fullscreen.get() {
                    "arrow.down.right.and.arrow.up.left"
                } else {
                    "arrow.up.left.and.arrow.down.right"
                })
                .key("term-fullscreen")
                .label("Toggle fullscreen")
                .on_press(move || {
                    trigger_haptic(Haptic::Selection);
                    state.terminal_fullscreen.update(|f| *f = !*f);
                }),
                HeaderItem::symbol("ellipsis.circle")
                    .key("term-more")
                    .label("Terminal actions")
                    .menu(menu_items),
            ];
            if let Some(item) = ios_header_reconnect_item(ui, state, None) {
                header_items.push(item);
            }
            header_items
        });
    } else {
        page = page.header(desktop_header);
    }

    page.child(
        view()
            .size_full()
            .flex_col()
            .min_h(px(0.))
            .child(when(
                move || entry_memo.with(Option::is_none),
                move || {
                    view()
                        .flex_1()
                        .justify_center()
                        .child(empty_state(
                            Icon::Terminal,
                            Tone::Neutral,
                            "Terminal ended",
                            "",
                            None,
                        ))
                },
            ))
            .child(when(move || entry_memo.with(Option::is_some), move || {
                let focus_req = move || canban_terminal::FocusRequest {
                    ticket: 0,
                    enabled: state.sheet.with(Option::is_none),
                };
                let offline_msg = move || {
                    if host_offline.get() {
                        "Terminal needs a connection".to_owned()
                    } else {
                        String::new()
                    }
                };

                let term_view = if !crate::backend::is_connected() {
                    let preview_content = format!(
                        "\x1b[1;36m{}\x1b[0m · Portable Ghostty VT\r\n$ ls -la\r\ntotal 48\r\ndrwxr-xr-x  crates/\r\n-rw-r--r--  Cargo.toml\r\n> ",
                        entry_memo.with_untracked(|entry| {
                            entry.as_ref().map(Entry::title).unwrap_or_default()
                        })
                    );
                    TerminalView::preview(
                        preview_content,
                        crate::utilities::terminal_theme,
                        move || crate::utilities::terminal_font(ui),
                        focus_req,
                    )
                } else {
                    live_terminal(ui, entry_memo, host_offline, focus_req)
                };

                term_view
                    .mobile_controls(true)
                    .offline_notice(offline_msg)
                    .on_fullscreen_toggle(move || {
                        state.terminal_fullscreen.update(|f| *f = !*f);
                    })
                    .into_element()
            })),
    )
}

pub(crate) fn create_terminal_sheet_body(ui: Ui, state: MobileState) -> impl IntoElement {
    let hosts = untracked(|| mobile_hosts(ui));
    let initial_host = hosts.first().map(|h| h.id.clone()).unwrap_or_default();
    let selected_host = signal(initial_host);
    let projects = untracked(|| ui.snapshot.with_untracked(|s| s.projects.clone()));
    let initial_proj = untracked(|| {
        let cur = ui.project.get_untracked();
        if !cur.is_empty() {
            cur
        } else {
            projects.first().map(|p| p.id.clone()).unwrap_or_default()
        }
    });
    let selected_proj = signal(initial_proj);

    view()
        .w_full()
        .gap_4()
        .children((!hosts.is_empty()).then(|| {
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("HOST", None))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .children(hosts.into_iter().map(move |h| {
                            let hid = h.id.clone();
                            let hid_bg = hid.clone();
                            let hid_fg = hid;
                            press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .px_3p5()
                                .rounded_full()
                                .bg(move || {
                                    if selected_host.get() == hid_bg {
                                        SELECTED
                                    } else {
                                        SURFACE
                                    }
                                })
                                .items_center()
                                .justify_center()
                                .child(
                                    text(h.name)
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || {
                                            if selected_host.get() == hid_fg {
                                                ACCENT
                                            } else {
                                                TEXT
                                            }
                                        }),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    selected_host.set(h.id.clone());
                                })
                        })),
                )
        }))
        .children((!projects.is_empty()).then(|| {
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("PROJECT", None))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .children(projects.into_iter().map(move |p| {
                            let pid = p.id.clone();
                            let pid_bg = pid.clone();
                            let pid_fg = pid;
                            press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .px_3p5()
                                .rounded_full()
                                .bg(move || {
                                    if selected_proj.get() == pid_bg {
                                        SELECTED
                                    } else {
                                        SURFACE
                                    }
                                })
                                .items_center()
                                .justify_center()
                                .child(
                                    text(p.name)
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || {
                                            if selected_proj.get() == pid_fg {
                                                ACCENT
                                            } else {
                                                TEXT
                                            }
                                        }),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    selected_proj.set(p.id.clone());
                                })
                        })),
                )
        }))
        .child(
            mobile_button("Start Shell", Variant::Primary, move |_| {
                let pid = selected_proj.get_untracked();
                let hid = selected_host.get_untracked();
                let mut params = json!({});
                if !pid.is_empty() {
                    params["project_id"] = json!(pid);
                }
                if !hid.is_empty() {
                    params["host_id"] = json!(hid);
                }
                if !crate::backend::is_connected() {
                    let before: std::collections::BTreeSet<String> = ui
                        .terminals
                        .entries
                        .with_untracked(|rows| rows.iter().map(|e| e.saved.id.clone()).collect());
                    crate::terminals::launch_custom(ui, params);
                    state.close_sheet();
                    if let Some(created) = ui.terminals.entries.with_untracked(|rows| {
                        rows.iter()
                            .find(|e| !before.contains(&e.saved.id))
                            .map(|e| e.saved.id.clone())
                    }) {
                        state.push_terminal(created);
                    }
                    return;
                }
                crate::terminals::launch_custom(ui, params);
                state.close_sheet();
            })
            .mt_1(),
        )
}
