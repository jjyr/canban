//! Mobile bottom sheet for manual workflow triggering (Card run/queue + Project Conversation -> Card promotion).

use super::{
    MobileRoute, MobileState,
    chrome::{MOBILE_BODY, mobile_footnote, trigger_haptic},
};
use crate::chats::turn_engine;
use crate::presenter::Ui;
use canban_ui_kit::{tokens::*, *};
use nsh_core::{Haptic, prelude::*};

pub(super) fn workflow_trigger_sheet_body(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    project_id: String,
    is_conversation: bool,
) -> impl IntoElement {
    let tid_stream = thread_id.clone();
    let is_streaming = computed(move || turn_engine::thread_is_streaming_reactive(ui, &tid_stream));

    let pid_entries = project_id.clone();
    let entries = computed(move || {
        ui.snapshot
            .with(|snap| crate::workflow_trigger::manual_workflows_for_project(snap, &pid_entries))
    });

    view()
        .w_full()
        .min_w(px(0.))
        .gap_2()
        .child(
            view()
                .w_full()
                .pb_1()
                .border_b_1()
                .border_color(BORDER_SUBTLE)
                .child(
                    text(move || {
                        let busy = is_streaming.get();
                        if is_conversation {
                            if busy { "Queue as Card" } else { "Run as Card" }
                        } else if busy {
                            "Queue Workflow"
                        } else {
                            "Run Workflow"
                        }
                    })
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(MUTED),
                ),
        )
        .child(dynamic(move || {
            let items = entries.get();
            if items.is_empty() {
                return view()
                    .w_full()
                    .py_5()
                    .items_center()
                    .child(mobile_footnote("No manual workflows"))
                    .into_element();
            }
            let mut list = view().w_full();
            for (idx, opt) in items.into_iter().enumerate() {
                let title = if opt.entry.eq_ignore_ascii_case("manual") {
                    opt.workflow_name.clone()
                } else {
                    format!("{} · {}", opt.workflow_name, opt.entry)
                };
                let summary = crate::workflow_trigger::format_step_summary(&opt.step_summary);
                let tid_fire = thread_id.clone();
                let wf_id = opt.workflow_id.clone();
                let entry_id = opt.entry.clone();
                list = list.child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(48.))
                        .py_2()
                        .when(idx > 0, |s| s.border_t_1().border_color(BORDER_SUBTLE))
                        .active(|s| s.opacity(0.72))
                        .disabled(move || ui.is_method_pending("workflow.trigger"))
                        .on_press(move || {
                            trigger_haptic(Haptic::Selection);
                            state.close_sheet();
                            crate::workflow_trigger::trigger_workflow(
                                ui,
                                tid_fire.clone(),
                                wf_id.clone(),
                                entry_id.clone(),
                                move |res| match res {
                                    Ok(Some(promoted_tid)) => {
                                        state.push_route(MobileRoute::Chat {
                                            thread_id: promoted_tid,
                                        });
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        let _ = ui.operation_error.try_set(err);
                                    }
                                },
                            );
                        })
                        .child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    view()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .gap_0p5()
                                        .child(
                                            text(title)
                                                .text_size(px(MOBILE_BODY))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(TEXT)
                                                .truncate(),
                                        )
                                        .children(
                                            (!summary.is_empty())
                                                .then(|| mobile_footnote(summary).truncate()),
                                        ),
                                )
                                .children(is_conversation.then(|| {
                                    icon_tinted(Icon::Forward, MUTED)
                                        .w(px(14.))
                                        .h(px(14.))
                                        .flex_shrink_0()
                                })),
                        ),
                );
            }
            list.into_element()
        }))
}
