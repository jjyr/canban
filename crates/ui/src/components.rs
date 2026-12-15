pub mod activity;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod agent_popover;
#[cfg(not(target_arch = "wasm32"))]
pub mod assignee_picker;
pub mod composer;
#[cfg(not(target_arch = "wasm32"))]
pub mod env_table;
pub mod git_workspace;
pub mod pr_status;
#[cfg(not(target_arch = "wasm32"))]
pub mod scheduling;
pub use activity::{activity_header, empty};
pub(crate) mod card_tile;
pub mod timeline_item;
use crate::presenter::*;
use canban_types::Event;
use canban_types::*;
use canban_ui_kit::{tokens::*, *};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use card_tile::card_terminal_icon_tint;
#[cfg(not(target_arch = "wasm32"))]
pub use card_tile::card_tile;
use nsh_core::prelude::*;
use serde_json::json;
pub use timeline_item::timeline_item;
#[cfg(not(target_arch = "wasm32"))]
pub fn run_panel(ui: Ui, entry: TerminalEntry) -> impl IntoElement {
    let run = entry.agent.expect("run_panel requires an Agent terminal");
    let id = entry.id;
    let mut panel = panel()
        .child(label(format!("@{} · {}", run.profile.id, run.state)))
        .child(muted(format!("{} · {}", run.stage, run.trigger)));
    panel = panel.child(read_text(run.instruction.clone()));
    let current = crate::terminals::model::conversations(&ui.snapshot.get_untracked())
        .into_iter()
        .find(|r| {
            r.card.id == run.card_id && r.agent().is_some_and(|a| a.profile.id == run.profile.id)
        });
    let (card_active, is_deliver_agent, already_queued_for_merge) =
        ui.snapshot.with_untracked(|s| {
            let active = s.cards.iter().any(|c| c.id == run.card_id && c.active());
            let deliver_run = s.workflow_runs.iter().find(|r| {
                r.card_id.as_deref() == Some(run.card_id.as_str())
                    && r.active()
                    && r.step_is_deliver()
                    && (r.terminal_id.as_deref() == Some(id.as_str())
                        || run.workflow_run_id.as_deref() == Some(r.id.as_str()))
            });
            (
                active,
                deliver_run.is_some(),
                deliver_run.is_some_and(|r| r.state == "waiting_delivery"),
            )
        });
    let core_replaced = run.connection_state == "replaced";
    let can_retry = (core_replaced || current.as_ref().is_none_or(crate::terminals::model::closed))
        && card_active
        && !already_queued_for_merge;
    if let Some(row) = current {
        if crate::terminals::model::binding(&row).is_some() {
            let row_id = row.id.clone();
            let card_id = run.card_id.clone();
            panel = panel.child(action(
                if row.id == id {
                    "Open Terminal"
                } else {
                    "Open current conversation"
                },
                Variant::Secondary,
                move |_| {
                    ui.open_card_with_terminal(card_id.clone(), Some(row_id.clone()));
                },
            ));
        } else if crate::terminals::model::can_resume(&row, &ui.runtimes.get_untracked()) {
            let row_id = row.id.clone();
            panel = panel.child(
                action("Resume Agent", Variant::Secondary, move |_| {
                    crate::terminals::navigation::resume(ui, &row_id)
                })
                .disabled(move || ui.is_method_pending("agent.open")),
            );
        }
    }
    let output_id = id.clone();
    let host_id = ui.snapshot.with(|s| s.card_host(&run.card_id).to_owned());
    panel = panel
        .child(muted(format!(
            "Run {} · {} · {}",
            run.number,
            run.terminal.as_deref().unwrap_or("no terminal"),
            run.cwd
        )))
        .child(muted(format!(
            "Host: {}",
            crate::hosts::host_name(ui, &host_id)
        )))
        .child(action(
            "Read terminal output",
            Variant::Secondary,
            move |_| load_text(ui, "execution.output", json!({"terminal_id":output_id})),
        ));
    if let Some(error) = run.error {
        panel = panel.child(label(error).text_color(DANGER));
    }
    if can_retry
        && (core_replaced
            || matches!(
                run.state.as_str(),
                "failed" | "blocked" | "needs_report" | "missing" | "unknown"
            ))
    {
        let retry_id = id.clone();
        panel = panel.child(
            action(
                if is_deliver_agent {
                    "Retry auto-merge"
                } else {
                    "Retry with a fresh Session"
                },
                Variant::Secondary,
                move |_| dispatch(ui, "execution.retry", json!({"terminal_id":retry_id})),
            )
            .disabled(move || ui.is_method_pending("execution.retry")),
        );
    }
    panel
}
#[cfg(not(target_arch = "wasm32"))]
pub fn output_panel(ui: Ui) -> impl IntoElement {
    panel()
        .child(
            view()
                .flex_row()
                .justify_between()
                .child(label("Output / report"))
                .child(action("Clear", Variant::Quiet, move |_| {
                    ui.output_request.set(ui.output_request.get_untracked() + 1);
                    ui.output.set(String::new());
                })),
        )
        .child(nsh_base::text_view().markdown(move || Some(ui.output.get().into())))
}
#[cfg(not(target_arch = "wasm32"))]
pub mod workflow;
