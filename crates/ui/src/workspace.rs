//! Board -> selected Card -> focused work; viewer close never controls the PTY.
use crate::{board, card, presenter::*, review};
use nsh_core::prelude::*;

pub fn screen(ui: Ui) -> impl IntoElement {
    if std::env::var_os("CANBAN_MOTION_TRACE").is_some() {
        eprintln!("motion workspace mounted");
    }
    if ui.page.get_untracked() == "review" {
        return review::screen(ui).into_element();
    }
    let selected = signal(ui.card.get_untracked());
    let requested = computed(move || ui.page.get() == "card" && !ui.card.get().is_empty());
    effect(move || {
        if requested.get() {
            selected.set(ui.card.get());
        }
    });
    let full = computed(move || {
        ui.narrow.get()
            || ui.card_standalone.get()
            || (ui.page.get() == "card" && ui.card_terminal_open.get())
    });
    let split_view = canban_ui_kit::split::reveal_split_dismissible(
        board::screen(ui).into_element(),
        move || {
            dynamic(move || {
                let id = selected.get();
                untracked(|| card::at(ui, id).into_element())
            })
            .into_element()
        },
        ui.board_width,
        full,
        requested,
        move || ui.dismiss_workspace_pane(),
    );
    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(crate::hosts::offline_banner(ui))
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .child(split_view),
        )
        .into_element()
}
