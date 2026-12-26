//! Shared production window frame, including split Terminal chrome and overlays.
use crate::{presenter::*, quick_open, screens, sidebar, terminals};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

pub const CHROME_LEFT_OFFSET: f32 = 10.0;
pub const CHROME_RIGHT_OFFSET: f32 = 10.0;

pub(crate) fn compute_chrome_padding(
    left_controls: f32,
    right_controls: f32,
    macos: bool,
) -> (f32, f32) {
    let left = if macos {
        left_controls.max(78.) + CHROME_LEFT_OFFSET
    } else {
        left_controls + CHROME_LEFT_OFFSET
    };
    let right = if macos {
        CHROME_RIGHT_OFFSET
    } else {
        right_controls + CHROME_RIGHT_OFFSET
    };
    (left, right)
}

pub fn chrome_left_padding() -> f32 {
    let tb = nsh_core::element::desktop::title_bar();
    compute_chrome_padding(tb.left.0, tb.right.0, cfg!(target_os = "macos")).0
}

pub fn chrome_right_padding() -> f32 {
    let tb = nsh_core::element::desktop::title_bar();
    compute_chrome_padding(tb.left.0, tb.right.0, cfg!(target_os = "macos")).1
}

/// Keep production and Gallery custom chrome on the same native window API.
pub fn configure_window_chrome() {
    let mut title_bar = nsh_core::desktop::TitleBarOptions::default();
    title_bar.style = nsh_core::desktop::TitleBarStyle::Hidden;
    title_bar.height = Some(px(42.));
    let mut attributes = nsh_core::desktop::WindowAttributes::default();
    attributes.title_bar = Some(title_bar);
    nsh_core::element::desktop::current_window().set(attributes);
}

fn subpage_chrome(
    ui: Ui,
    back_label: Option<(&'static str, &'static str)>,
    title: impl IntoReactive<SharedString> + 'static,
) -> View {
    let mut left = view()
        .flex_row()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .window_drag(false);
    if let Some((label_text, dest)) = back_label {
        left = left.child(compact_action(label_text, Variant::Quiet, move |_| {
            ui.navigate(dest)
        }));
    }
    left = left.child(
        label(title)
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(13.5))
            .truncate()
            .min_w(px(0.)),
    );
    view()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex_row()
        .items_center()
        .gap_2()
        .pl_2()
        .window_drag(true)
        .child(left)
        .child(view().flex_1().h_full().window_drag(true))
}

#[derive(Clone, PartialEq, Eq)]
enum ChromeMode {
    Board,
    FullCard,
    Subpage(String),
}

fn route_chrome(ui: Ui) -> impl IntoElement {
    let mode = computed(move || {
        let p = ui.page.get();
        let full_card = p == "card" && (ui.card_standalone.get() || ui.narrow.get());
        if matches!(p.as_str(), "board" | "new-card") || (p == "card" && !full_card) {
            ChromeMode::Board
        } else if full_card {
            ChromeMode::FullCard
        } else {
            ChromeMode::Subpage(p)
        }
    });
    dynamic(move || {
        let current = mode.get();
        untracked(|| match current {
            ChromeMode::Board => crate::board::chrome_bar(ui).into_element(),
            ChromeMode::FullCard => {
                let full_card_title = computed(move || {
                    let proj = ui
                        .current_project()
                        .map(|pr| ui.snapshot.with(|s| s.project_display_name(&pr.id)))
                        .unwrap_or_default();
                    if let Some(c) = ui.current_card() {
                        format!("{proj} / Task #{} · {}", c.number, c.title)
                    } else {
                        proj
                    }
                });
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .overflow_hidden()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .pl_2()
                    .window_drag(true)
                    .child(
                        view()
                            .flex_shrink(1.0)
                            .min_w(px(0.))
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .window_drag(false)
                            .child(view().flex_shrink_0().child(compact_action(
                                "← Board",
                                Variant::Quiet,
                                move |_| {
                                    ui.close_card();
                                },
                            )))
                            .child(
                                view()
                                    .flex_shrink(1.0)
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .flex_row()
                                    .items_center()
                                    .tooltip(
                                        hint_tooltip(move || {
                                            SharedString::from(full_card_title.get())
                                        })
                                        .placement(Placement::Bottom),
                                    )
                                    .child(
                                        label(move || full_card_title.get())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_size(px(13.5))
                                            .flex_shrink(1.0)
                                            .min_w(px(0.))
                                            .truncate(),
                                    ),
                            ),
                    )
                    .child(view().flex_1().min_w(px(0.)).h_full().window_drag(true))
                    .into_element()
            }
            ChromeMode::Subpage(p) => match p.as_str() {
                "chats" | "inbox" => crate::chats::chrome_bar(ui).into_element(),
                "insights" => crate::insights::chrome_bar(ui).into_element(),
                "schedules" => crate::schedules::chrome_bar(ui).into_element(),
                "github-account" => subpage_chrome(
                    ui,
                    Some(("← Settings", "settings")),
                    "GitHub / Account & access",
                )
                .into_element(),
                "github-repository" => {
                    subpage_chrome(ui, Some(("← Board", "board")), move || {
                        ui.current_project()
                            .map(|pr| {
                                let name = ui.snapshot.with(|s| s.project_display_name(&pr.id));
                                format!("{name} / GitHub repository")
                            })
                            .unwrap_or_else(|| "GitHub repository".into())
                    })
                    .into_element()
                }
                "workflows" => crate::workflows::chrome_bar(ui).into_element(),
                "review" => view()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .pl_2()
                    .window_drag(true)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w(px(0.))
                            .window_drag(false)
                            .child(icon(Icon::Compare).w(px(14.)).h(px(14.)))
                            .child(
                                label(move || {
                                    if let Some(c) = ui.current_card() {
                                        let proj = ui
                                            .snapshot
                                            .with(|s| s.project_display_name(&c.project_id));
                                        if ui.snapshot.with(|s| s.has_remote_hosts()) {
                                            format!("Git · {proj} · #{} {}", c.number, c.title)
                                        } else {
                                            format!("Git · #{} {}", c.number, c.title)
                                        }
                                    } else if let Some(pr) = ui.current_project() {
                                        let proj =
                                            ui.snapshot.with(|s| s.project_display_name(&pr.id));
                                        format!("Git · {proj}")
                                    } else {
                                        "Git".into()
                                    }
                                })
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(13.5))
                                .truncate()
                                .min_w(px(0.)),
                            ),
                    )
                    .child(view().flex_1().h_full().window_drag(true))
                    .into_element(),
                "settings" => subpage_chrome(ui, None, "Settings").into_element(),
                "archive" => {
                    let on_cards = computed(move || {
                        crate::archive::active_tab(ui) == crate::archive::ArchiveTab::Cards
                    });
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .pl_2()
                        .window_drag(true)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .min_w(px(0.))
                                .window_drag(false)
                                .child(compact_action(
                                    move || {
                                        if on_cards.get() {
                                            "← Board"
                                        } else {
                                            "← Chats"
                                        }
                                    },
                                    Variant::Quiet,
                                    move |_| {
                                        if crate::archive::active_tab(ui)
                                            == crate::archive::ArchiveTab::Cards
                                        {
                                            ui.navigate("board");
                                        } else {
                                            ui.navigate("chats");
                                        }
                                    },
                                ))
                                .child(
                                    label("Archive")
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(13.5))
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        )
                        .child(view().flex_1().h_full().window_drag(true))
                        .into_element()
                }
                "drafts" => subpage_chrome(ui, Some(("← Board", "board")), "Drafts").into_element(),
                "new-project" => {
                    let back_label = move || match ui
                        .new_project_return_page
                        .get()
                        .filter(|p| !p.is_empty() && p != "new-project")
                        .as_deref()
                    {
                        Some("board") | None => "← Board",
                        _ => "← Back",
                    };
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .pl_2()
                        .window_drag(true)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .min_w(px(0.))
                                .window_drag(false)
                                .child(compact_action(back_label, Variant::Quiet, move |_| {
                                    let dest = ui.new_project_return_destination();
                                    ui.navigate(&dest);
                                }))
                                .child(
                                    label("New Project")
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(13.5))
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        )
                        .child(view().flex_1().h_full().window_drag(true))
                        .into_element()
                }
                "project-location" => subpage_chrome(ui, Some(("← Board", "board")), move || {
                    ui.current_project()
                        .map(|pr| {
                            let name = ui.snapshot.with(|s| s.project_display_name(&pr.id));
                            format!("{name} / Work location")
                        })
                        .unwrap_or_else(|| "Work location".into())
                })
                .into_element(),
                "agent-setup" => {
                    subpage_chrome(ui, Some(("← Settings", "settings")), "Agent Setup")
                        .into_element()
                }
                "overview" | "agents" => {
                    subpage_chrome(ui, None, "Activity & Overview").into_element()
                }
                _ => view().flex_1().h_full().window_drag(true).into_element(),
            },
        })
    })
}

pub fn backend_notice(ui: Ui) -> impl IntoElement {
    when(
        move || !ui.backend_notice.get().is_empty(),
        move || {
            canban_ui_kit::notice(
                move || ui.backend_notice.get(),
                canban_ui_kit::Tone::Attention,
            )
        },
    )
}

fn is_workspace_page(page: &str) -> bool {
    matches!(page, "board" | "card" | "new-card")
        || !matches!(
            page,
            "chats"
                | "agent-setup"
                | "workflows"
                | "project-location"
                | "new-project"
                | "overview"
                | "agents"
                | "review"
                | "drafts"
                | "archive"
                | "settings"
                | "insights"
                | "inbox"
                | "schedules"
                | "github-account"
                | "github-repository"
        )
}

fn pane_screen(ui: Ui, root_window_size: Signal<(f32, f32)>) -> View {
    let left = ui.pane_side == crate::panes::Side::Left;
    let is_workspace = computed(move || is_workspace_page(&ui.page.get()));
    let is_settings = computed(move || ui.page.get() == "settings");
    let settings_mounted = signal(is_settings.get_untracked());
    effect(move || {
        if is_settings.get() && !settings_mounted.get_untracked() {
            settings_mounted.set(true);
        }
    });
    let workspace_mounted = signal(is_workspace.get_untracked());
    effect(move || {
        if is_workspace.get() && !workspace_mounted.get_untracked() {
            workspace_mounted.set(true);
        }
    });
    let subpage_route = computed(move || {
        let page = ui.page.get();
        if page == "settings" || is_workspace_page(&page) {
            None
        } else if matches!(
            page.as_str(),
            "chats" | "agent-setup" | "new-project" | "github-account" | "inbox"
        ) {
            Some((page, String::new(), String::new()))
        } else {
            Some((page, ui.card.get(), ui.project.get()))
        }
    });
    if !left {
        effect(move || {
            let next = root_window_size.get();
            let prev = ui.window_size.get_untracked();
            if (next.0 - prev.0).abs() > 0.5 || (next.1 - prev.1).abs() > 0.5 {
                ui.window_size.set(next);
            }
        });
    }
    effect(move || {
        let breakpoint = 950.;
        ui.narrow.set(root_window_size.get().0 + 0.5 < breakpoint);
    });
    // Unify non-standalone desktop Task previews into the single Right Workbench
    // (`Task` tab) so Board never stacks a second slide-over Card drawer beside it.
    let last_terminal_focus = stored(ui.terminals.focus.get_untracked());
    effect(move || {
        let page = ui.page.get();
        let card = ui.card.get();
        let standalone = ui.card_standalone.get();
        let narrow = ui.narrow.get();
        let term_focus = ui.terminals.focus.get_untracked();
        let prev_term_focus = last_terminal_focus.replace(term_focus);
        if page == "card" && !card.is_empty() && !standalone && !narrow {
            let keep_shell = term_focus != prev_term_focus
                && ui.files.sidebar_open.get_untracked()
                && ui.files.workbench_tab.get_untracked()
                    == crate::files::sidebar::WorkbenchTab::Shell;
            let preview_id = card.clone();
            batch(move || {
                crate::files::sidebar::bind_card_worktree_untracked(ui, &preview_id);
                ui.files.drilled_card.set(Some(preview_id.clone()));
                ui.files.workbench_card_preview.set(Some(preview_id));
                ui.page.set("board".into());
                if !keep_shell {
                    crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Board);
                }
            });
        }
    });
    view().flex_1().min_h(px(0.)).bg(BACKGROUND).child(
        view()
            .flex_1()
            .min_h(px(0.))
            .child(
                view()
                    .h(px(42.))
                    .flex_shrink_0()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .bg(canban_ui_kit::tokens::SURFACE)
                    .border_b_1()
                    .border_color(canban_ui_kit::tokens::BORDER)
                    .window_drag(true)
                    .pl(move || px(if left { chrome_left_padding() } else { 8. }))
                    .pr(move || {
                        let at_right_edge = if left {
                            !ui.panes.open.get() && !ui.files.sidebar_open.get()
                        } else {
                            !ui.files.sidebar_open.get()
                        };
                        px(if at_right_edge {
                            chrome_right_padding()
                        } else {
                            8.
                        })
                    })
                    .children(left.then(|| {
                        #[cfg(target_os = "macos")]
                        let tip = "Toggle sidebar · ⌘\\";
                        #[cfg(not(target_os = "macos"))]
                        let tip = "Toggle sidebar · Ctrl+\\";
                        chrome_button(Icon::Sidebar, tip, move |_| {
                            crate::chats::state::toggle_sidebar(ui);
                        })
                    }))
                    .child(crate::navigation::controls(ui))
                    .child(crate::panes::compact_switch(ui))
                    .on_press_down(move || {
                        ui.files.sidebar_focused.set(false);
                        ui.focus_pane();
                    })
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .child(route_chrome(ui)),
                    )
                    .children(left.then(|| {
                        view()
                            .flex_shrink_0()
                            .child(crate::files::sidebar::button(ui))
                    }))
                    .children(
                        left.then(|| view().flex_shrink_0().child(crate::hosts::trigger_pill(ui))),
                    )
                    .children(
                        (!left)
                            .then(|| view().flex_shrink_0().child(crate::panes::close_button(ui))),
                    ),
            )
            .child(
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .flex_row()
                    .children(left.then(|| sidebar(ui)))
                    .child(crate::panes::focused(
                        ui,
                        view()
                            .flex_1()
                            .min_h(px(0.))
                            .min_w(px(0.))
                            .child(
                                view()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .min_w(px(0.))
                                    .child(when(
                                        move || workspace_mounted.get(),
                                        move || {
                                            view()
                                                .flex_1()
                                                .min_h(px(0.))
                                                .min_w(px(0.))
                                                .style_when(
                                                    move || !is_workspace.get(),
                                                    |s| s.hidden(),
                                                )
                                                .accessibility_elements_hidden(move || {
                                                    !is_workspace.get()
                                                })
                                                .pointer_events(move || {
                                                    if is_workspace.get() {
                                                        PointerEvents::Auto
                                                    } else {
                                                        PointerEvents::None
                                                    }
                                                })
                                                .child(crate::workspace::screen(ui))
                                        },
                                    ))
                                    .child(when(
                                        move || settings_mounted.get(),
                                        move || {
                                            view()
                                                .flex_1()
                                                .min_h(px(0.))
                                                .min_w(px(0.))
                                                .style_when(
                                                    move || !is_settings.get(),
                                                    |s| s.hidden(),
                                                )
                                                .accessibility_elements_hidden(move || {
                                                    !is_settings.get()
                                                })
                                                .pointer_events(move || {
                                                    if is_settings.get() {
                                                        PointerEvents::Auto
                                                    } else {
                                                        PointerEvents::None
                                                    }
                                                })
                                                .child(crate::settings::screen(ui))
                                        },
                                    ))
                                    .child(dynamic(move || {
                                        let Some((page, _, _)) = subpage_route.get() else {
                                            return view().into_element();
                                        };
                                        untracked(|| screens::screen(ui, &page))
                                    })),
                            )
                            .child(backend_notice(ui))
                            .children(left.then(|| crate::utilities::bar(ui)))
                            .into_element(),
                    )),
            ),
    )
}

pub fn screen(ui: Ui) -> impl IntoElement {
    let root_window_size = ui.window_size;
    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .on_layout(move |b: &Bounds<Points>| {
            let next = (b.size.width.0, b.size.height.0);
            let prev = root_window_size.get_untracked();
            if (next.0 - prev.0).abs() > 0.5 || (next.1 - prev.1).abs() > 0.5 {
                root_window_size.set(next);
            }
        })
        .child(crate::files::sidebar::workspace(
            ui,
            crate::panes::layout(ui, move |pane| {
                pane_screen(pane, root_window_size).into_element()
            }),
        ))
        .child({
            let toast_open =
                computed(move || ui.operation_error.get().is_empty() && !ui.toast.get().is_empty());
            let toast_presence = canban_ui_kit::motion::Presence::new(toast_open);
            let toast_text = signal(ui.toast.get_untracked());
            effect(move || {
                let next = ui.toast.get();
                if !next.is_empty() {
                    toast_text.set(next);
                }
            });
            when(
                move || toast_presence.mounted.get(),
                move || {
                    view()
                        .element_ref(&toast_presence.region)
                        .bind_opacity(&toast_presence.opacity)
                        .absolute()
                        .bottom(px(44.))
                        .right(px(16.))
                        .max_w(px(420.))
                        .px_3()
                        .py_2()
                        .bg(canban_ui_kit::tokens::SURFACE)
                        .border_1()
                        .border_color(canban_ui_kit::tokens::BORDER)
                        .rounded(px(RADIUS))
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .pointer_events(PointerEvents::None)
                        .child(
                            canban_ui_kit::icon_tinted(
                                canban_ui_kit::Icon::Check,
                                canban_ui_kit::tokens::ACCENT,
                            )
                            .w(px(15.))
                            .h(px(15.)),
                        )
                        .child(
                            canban_ui_kit::label(move || toast_text.get())
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .min_w(px(0.)),
                        )
                },
            )
        })
        .child({
            let err_open = computed(move || !ui.operation_error.get().is_empty());
            let err_presence = canban_ui_kit::motion::Presence::new(err_open);
            let err_text = signal(canban_types::sanitize_error_message(
                &ui.operation_error.get_untracked(),
                canban_types::MAX_ERROR_MESSAGE_BYTES,
            ));
            effect(move || {
                let next = ui.operation_error.get();
                if !next.is_empty() {
                    err_text.set(canban_types::sanitize_error_message(
                        &next,
                        canban_types::MAX_ERROR_MESSAGE_BYTES,
                    ));
                }
            });
            when(
                move || err_presence.mounted.get(),
                move || {
                    view()
                        .element_ref(&err_presence.region)
                        .bind_opacity(&err_presence.opacity)
                        .absolute()
                        .bottom(px(44.))
                        .right(px(16.))
                        .w(px(560.))
                        .max_w(Percentage(0.92))
                        .max_h(px(320.))
                        .overflow_hidden()
                        .px_3()
                        .py_2()
                        .bg(canban_ui_kit::tokens::DANGER_SURFACE)
                        .border_1()
                        .border_color(canban_ui_kit::tokens::DANGER)
                        .rounded(px(RADIUS))
                        .flex_row()
                        .items_start()
                        .gap_2()
                        .pointer_events(move || {
                            if err_open.get() {
                                PointerEvents::Auto
                            } else {
                                PointerEvents::None
                            }
                        })
                        .child(
                            scroll().flex_1().min_w(px(0.)).max_h(px(300.)).child(
                                canban_ui_kit::label(move || err_text.get())
                                    .text_color(canban_ui_kit::tokens::DANGER)
                                    .select_text()
                                    .w_full()
                                    .min_w(px(0.)),
                            ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(canban_ui_kit::copy_icon_button(
                                    "Copy error message",
                                    "Copy error",
                                    30.,
                                    16.,
                                    canban_ui_kit::tokens::INSET,
                                    Placement::Top,
                                    move || {
                                        let msg = err_text.get_untracked();
                                        if !msg.is_empty() {
                                            drop(set_clipboard_text(&msg));
                                            ui.status.set("Copied error to clipboard".into());
                                        }
                                    },
                                ))
                                .child(canban_ui_kit::chrome_button(
                                    canban_ui_kit::Icon::Close,
                                    "Dismiss message",
                                    move |_| ui.operation_error.set(String::new()),
                                )),
                        )
                },
            )
        })
        .child(dynamic(move || {
            let target = ui.focused_pane();
            crate::github::new_card_modal(target)
        }))
        .child(dynamic(move || {
            let target = ui.focused_pane();
            quick_open::overlay(target)
        }))
        .child(crate::utilities::overlay(ui))
        .child(dynamic(move || {
            let target = ui.focused_pane();
            view()
                .child(terminals::rename_dialog(target))
                .child(terminals::close_confirm_dialog(target))
                .child(crate::review::git_ops::render_discard_modal(target))
                .child(when(
                    move || target.overlays.image_preview.with(Option::is_some),
                    move || {
                        crate::image_preview::desktop_lightbox_dialog(
                            ui,
                            target.overlays.image_preview,
                        )
                    },
                ))
        }))
        .child(crate::terminals::worktrees::modals(ui))
        .child(crate::projects::archive_confirm_modal(ui))
        .child(crate::projects::restore_project_modal(ui))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_padding_preserves_macos_traffic_lights_and_clears_linux_right_csd_buttons() {
        assert_eq!(compute_chrome_padding(0., 0., true), (88., 10.));
        assert_eq!(compute_chrome_padding(84., 0., true), (94., 10.));
        // GNOME / KDE right-side window buttons: no 78pt phantom left gap, full right inset.
        assert_eq!(compute_chrome_padding(0., 92., false), (10., 102.));
        // Linux left-side window buttons (custom gtk-decoration-layout): left inset grows cleanly.
        assert_eq!(compute_chrome_padding(76., 0., false), (86., 10.));
    }
}
