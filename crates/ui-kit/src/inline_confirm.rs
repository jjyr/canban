//! Flat inline confirm/cancel strip without modal traps.
use super::{Tone, Variant, compact_action, label, tokens::*, tone_colors};
use nsh_core::prelude::*;

pub fn inline_confirm(
    prompt: impl IntoReactive<SharedString>,
    confirm_label: impl IntoReactive<SharedString>,
    tone: Tone,
    on_confirm: impl Fn(&()) + 'static,
    on_cancel: impl Fn(&()) + 'static,
) -> View {
    let (bg, fg) = tone_colors(tone);
    let confirm_variant = match tone {
        Tone::Danger => Variant::Danger,
        _ => Variant::Primary,
    };
    view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_stretch()
        .bg(bg)
        .child(view().w(px(2.)).flex_shrink_0().bg(fg))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(SPACE_SM))
                .px(px(SPACE_MD))
                .py(px(SPACE_SM))
                .child(
                    label(prompt)
                        .text_size(px(CAPTION_SIZE))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .flex_row()
                        .items_center()
                        .gap(px(SPACE_XS))
                        .child(compact_action("Cancel", Variant::Quiet, on_cancel))
                        .child(compact_action(confirm_label, confirm_variant, on_confirm)),
                ),
        )
}
