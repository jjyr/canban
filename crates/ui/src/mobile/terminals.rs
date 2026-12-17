//! Mobile `Terminals` tab (`Card Agents` / `Worktrees` / `Shells` hairline list with Agent brand icons,
//! plain-shell command status, Interrupt/Close actions, and lightweight Shell creation Sheet)
//! and pushed full-screen `Terminal` route.
use super::{
    CardSegment, MobileSheet, MobileState,
    chrome::{
        confirm_destructive, disclosure_chevron, empty_state, hairline_list_inset,
        ios_header_reconnect_item, is_ios, is_mobile_os, mobile_button, mobile_footnote,
        mobile_header_reconnect_indicator, mobile_inline_button, mobile_title, section_header,
        tab_scroll_bottom_pad, trigger_haptic,
    },
    mobile_hosts,
};
use crate::{presenter::*, terminals::Entry};
use canban_terminal::{FocusRequest, LiveBinding, TerminalView};
use canban_types::ManagedTerminalKind;
use canban_ui_kit::{pull_refresh_scroll, tokens::*, *};
use nsh_base::{MenuButtonItem, context_menu, nav_page};
use nsh_core::{
    Haptic,
    element::{desktop::MenuItem, header::HeaderItem},
    prelude::*,
};
use serde_json::json;
use std::borrow::Cow;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusMarkKind {
    LiveWorking,
    CommandRunning,
    MutedDot,
    BlockedShield,
    BlockedHelp,
    AttentionInfo,
    DoneCheck,
    ErrorTriangle,
}

#[allow(dead_code)]
fn status_mark_kind(e: &Entry) -> Option<StatusMarkKind> {
    use canban_types::HerdrStatus;
    match e.herdr_status() {
        HerdrStatus::Ended => None,
        HerdrStatus::PlainShell => match e.saved.shell_command() {
            Some(cmd) => match cmd.exit_code {
                None => Some(StatusMarkKind::CommandRunning),
                Some(0) => Some(StatusMarkKind::DoneCheck),
                Some(_) => Some(StatusMarkKind::ErrorTriangle),
            },
            None => None,
        },
        HerdrStatus::Working => Some(StatusMarkKind::LiveWorking),
        HerdrStatus::Starting | HerdrStatus::Queued | HerdrStatus::Closing => {
            Some(StatusMarkKind::MutedDot)
        }
        HerdrStatus::Blocked => match e.runtime_wait().map(|w| w.kind.as_str()) {
            Some("permission" | "approval" | "command" | "tool" | "bash" | "file") => {
                Some(StatusMarkKind::BlockedShield)
            }
            _ => Some(StatusMarkKind::BlockedHelp),
        },
        HerdrStatus::Done => {
            if e.needs_attention() {
                Some(StatusMarkKind::AttentionInfo)
            } else {
                Some(StatusMarkKind::DoneCheck)
            }
        }
        HerdrStatus::Idle => {
            if e.needs_attention() {
                Some(StatusMarkKind::AttentionInfo)
            } else {
                Some(StatusMarkKind::MutedDot)
            }
        }
        HerdrStatus::Error | HerdrStatus::Disconnected => Some(StatusMarkKind::ErrorTriangle),
    }
}

#[allow(dead_code)]
fn render_status_mark(kind: StatusMarkKind) -> AnyElement {
    match kind {
        StatusMarkKind::LiveWorking => live_dot(ACCENT).into_element(),
        StatusMarkKind::CommandRunning => status_dot(ACCENT).into_element(),
        StatusMarkKind::MutedDot => view()
            .w(px(6.))
            .h(px(6.))
            .rounded_full()
            .bg(MUTED)
            .flex_shrink_0()
            .pointer_events(PointerEvents::None)
            .into_element(),
        StatusMarkKind::BlockedShield => icon_tinted(Icon::ShieldAlert, ATTENTION)
            .w(px(13.))
            .h(px(13.))
            .flex_shrink_0()
            .into_element(),
        StatusMarkKind::BlockedHelp => icon_tinted(Icon::CircleHelp, ATTENTION)
            .w(px(13.))
            .h(px(13.))
            .flex_shrink_0()
            .into_element(),
        StatusMarkKind::AttentionInfo => icon_tinted(Icon::Info, ATTENTION)
            .w(px(13.))
            .h(px(13.))
            .flex_shrink_0()
            .into_element(),
        StatusMarkKind::DoneCheck => icon_tinted(Icon::Check, SUCCESS)
            .w(px(13.))
            .h(px(13.))
            .flex_shrink_0()
            .into_element(),
        StatusMarkKind::ErrorTriangle => icon_tinted(Icon::TriangleAlert, DANGER)
            .w(px(13.))
            .h(px(13.))
            .flex_shrink_0()
            .into_element(),
    }
}

#[allow(dead_code)]
fn sidebar_status_spec(e: &Entry) -> Option<(Cow<'static, str>, ThemeColor)> {
    use canban_types::HerdrStatus;
    let st = e.herdr_status();
    let (word, color): (Cow<'static, str>, ThemeColor) = match st {
        HerdrStatus::Ended => return None,
        HerdrStatus::PlainShell => {
            let cmd = e.saved.shell_command()?;
            match cmd.exit_code {
                None => {
                    let text = if cmd.label.is_empty() {
                        Cow::Borrowed("Running")
                    } else {
                        Cow::Owned(cmd.label.clone())
                    };
                    (text, MUTED)
                }
                Some(0) => (Cow::Borrowed(""), SUCCESS),
                Some(code) => (Cow::Owned(format!("exit {code}")), DANGER),
            }
        }
        HerdrStatus::Working => (Cow::Borrowed("Working"), ACCENT),
        HerdrStatus::Starting => (Cow::Borrowed("Starting"), MUTED),
        HerdrStatus::Queued => (Cow::Borrowed("Queued"), MUTED),
        HerdrStatus::Closing => (Cow::Borrowed("Closing"), MUTED),
        HerdrStatus::Blocked => (Cow::Borrowed("Blocked"), ATTENTION),
        HerdrStatus::Done => {
            if e.needs_attention() {
                (Cow::Borrowed("Needs you"), ATTENTION)
            } else {
                (Cow::Borrowed("Done"), SUCCESS)
            }
        }
        HerdrStatus::Idle => {
            if e.needs_attention() {
                (Cow::Borrowed("Needs you"), ATTENTION)
            } else {
                (Cow::Borrowed("Idle"), MUTED)
            }
        }
        HerdrStatus::Error => (Cow::Borrowed("Error"), DANGER),
        HerdrStatus::Disconnected => (Cow::Borrowed("Offline"), DANGER),
    };
    Some((word, color))
}

#[allow(dead_code)]
#[derive(Clone, PartialEq)]
struct TerminalListRow {
    id: String,
    card_id: Option<String>,
    title: String,
    subtitle: String,
    icon: Icon,
    icon_tint: ThemeColor,
    mark: Option<StatusMarkKind>,
    status_word: String,
    status_color: ThemeColor,
}

#[allow(dead_code)]
#[derive(Clone, PartialEq, Default)]
struct TerminalsTabModel {
    card_agents: Vec<TerminalListRow>,
    worktrees: Vec<TerminalListRow>,
    shells: Vec<TerminalListRow>,
}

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

#[allow(dead_code)]
fn to_row(e: &Entry) -> TerminalListRow {
    let (icon, provider_name) = e.provider().unwrap_or((
        if e.agent.is_some() {
            Icon::Agent
        } else {
            Icon::Terminal
        },
        String::new(),
    ));

    let mark = status_mark_kind(e);
    let (status_word, status_color) = sidebar_status_spec(e)
        .map(|(w, c)| (w.into_owned(), c))
        .unwrap_or_else(|| (String::new(), MUTED));

    let icon_tint = if e.needs_attention() || e.herdr_status().is_attention() {
        ATTENTION
    } else if e.herdr_status().is_working() {
        ACCENT
    } else if status_color == DANGER {
        DANGER
    } else {
        MUTED
    };

    let mut sub_parts = Vec::new();
    if !e.project_name.is_empty() {
        sub_parts.push(e.project_name.clone());
    }
    if !provider_name.is_empty() && e.agent.is_some() {
        sub_parts.push(provider_name);
    }
    if let Some(cwd) = e.cwd()
        && sub_parts.is_empty()
    {
        let short = cwd.rsplit('/').next().unwrap_or(&cwd).to_owned();
        if !short.is_empty() {
            sub_parts.push(short);
        }
    }
    if sub_parts.is_empty() {
        sub_parts.push(e.host_id.clone());
    }

    TerminalListRow {
        id: e.saved.id.clone(),
        card_id: e.card.as_ref().map(|c| c.id.clone()),
        title: e.title(),
        subtitle: sub_parts.join(" · "),
        icon,
        icon_tint,
        mark,
        status_word,
        status_color,
    }
}

#[allow(dead_code)]
fn build_terminals_model(ui: Ui) -> TerminalsTabModel {
    ui.terminal_entries.with(|entries| {
        let mut out = TerminalsTabModel::default();
        for e in entries.iter().filter(|e| e.listed()) {
            let row = to_row(e);
            if e.card.is_some() && e.agent.is_some() {
                out.card_agents.push(row);
            } else if matches!(e.managed_kind(), Some(ManagedTerminalKind::MergeQueue))
                || e.location.as_ref().is_some_and(|l| l.worktree_id.is_some())
            {
                out.worktrees.push(row);
            } else {
                out.shells.push(row);
            }
        }
        out
    })
}

#[allow(dead_code)]
fn render_terminal_row(ui: Ui, row: TerminalListRow, state: MobileState) -> AnyElement {
    let tid = row.id.clone();
    let tid_menu = row.id.clone();
    let title_close = row.title.clone();
    let card_menu = row.card_id.clone();

    let row_btn = press_target()
        .w_full()
        .min_h(px(56.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .cursor_pointer()
        .active(|s| s.opacity(0.72))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_3()
                .flex_1()
                .min_w(px(0.))
                .child(
                    icon_tinted(row.icon, row.icon_tint)
                        .w(px(18.))
                        .h(px(18.))
                        .flex_shrink_0(),
                )
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .gap_0p5()
                        .child(
                            text(row.title)
                                .text_size(px(15.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate()
                                .min_w(px(0.)),
                        )
                        .child(mobile_footnote(row.subtitle).truncate().min_w(px(0.))),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .children(row.mark.map(render_status_mark))
                .children((!row.status_word.is_empty()).then(|| {
                    text(row.status_word)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(row.status_color)
                }))
                .child(disclosure_chevron()),
        )
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.push_terminal(tid.clone());
        });

    if !is_mobile_os() {
        return row_btn.into_element();
    }

    let mut items = vec![MenuButtonItem::new("open", "Open Terminal").icon("terminal")];
    if card_menu.is_some() {
        items.push(MenuButtonItem::new("card", "Open Task").icon("doc.text"));
    }
    items.push(MenuButtonItem::new("interrupt", "Interrupt (^C)").icon("stop.circle"));
    items.push(MenuButtonItem::section(
        "",
        [MenuButtonItem::new("close", "Close Terminal").icon("xmark.circle")],
    ));

    context_menu()
        .w_full()
        .items(items)
        .trigger(row_btn)
        .on_select(move |choice: &SharedString| {
            trigger_haptic(Haptic::Selection);
            match choice.as_ref() {
                "open" => state.push_terminal(tid_menu.clone()),
                "card" => {
                    if let Some(cid) = &card_menu {
                        state.push_card(cid.clone(), CardSegment::Conversation);
                    }
                }
                "interrupt" => interrupt_terminal(ui, tid_menu.clone()),
                "close" => {
                    close_terminal_confirmed(ui, tid_menu.clone(), title_close.clone(), None)
                }
                _ => {}
            }
        })
        .into_element()
}

#[allow(dead_code)]
fn render_group(
    ui: Ui,
    title: &'static str,
    rows: Vec<TerminalListRow>,
    state: MobileState,
) -> Option<View> {
    if rows.is_empty() {
        return None;
    }
    let rendered: Vec<AnyElement> = rows
        .into_iter()
        .map(|row| render_terminal_row(ui, row, state))
        .collect();
    Some(
        view()
            .w_full()
            .child(view().px_4().child(section_header(title, None)))
            .child(hairline_list_inset(rendered, 44.0)),
    )
}

#[allow(dead_code)]
pub(crate) fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let scroll_ref = element_ref();
    let refreshing = signal(false);
    let model = computed(move || build_terminals_model(ui));

    let body = pull_refresh_scroll(
        scroll().w_full().bg(BACKGROUND).child(
            view()
                .w_full()
                .pt_2()
                .pb(px(tab_scroll_bottom_pad()))
                .gap_4()
                .child(dynamic(move || {
                    let m = model.get();
                    if m.card_agents.is_empty() && m.shells.is_empty() && m.worktrees.is_empty() {
                        return empty_state(
                            Icon::Terminal,
                            Tone::Neutral,
                            "No open terminals",
                            "",
                            Some(
                                mobile_inline_button("New Terminal", Variant::Primary, move |_| {
                                    state.open_sheet(MobileSheet::CreateTerminal);
                                })
                                .into_element(),
                            ),
                        )
                        .into_element();
                    }
                    let mut col = view().w_full().gap_5();
                    if let Some(s) = render_group(ui, "CARD AGENTS", m.card_agents, state) {
                        col = col.child(s);
                    }
                    if let Some(s) = render_group(ui, "WORKTREES", m.worktrees, state) {
                        col = col.child(s);
                    }
                    if let Some(s) = render_group(ui, "SHELLS", m.shells, state) {
                        col = col.child(s);
                    }
                    col.into_element()
                })),
        ),
        scroll_ref,
        move || refreshing.get(),
        move || refresh_from_pull(ui, refreshing),
    );

    view()
        .size_full()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(body)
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
        ui.terminal_entries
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
                                .rounded(px(8.))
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
                        .rounded(px(8.))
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
                        .terminal_entries
                        .with_untracked(|rows| rows.iter().map(|e| e.saved.id.clone()).collect());
                    crate::terminals::launch_custom(ui, params);
                    state.close_sheet();
                    if let Some(created) = ui.terminal_entries.with_untracked(|rows| {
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
