//! Generic declarative definition/run viewer, shared with the native Gallery.
use super::*;

pub fn run_view(run: WorkflowRun) -> impl IntoElement {
    let mut content = panel()
        .gap_2()
        .child(label(run.definition.name.clone()))
        .child(muted(format!(
            "Revision {} · {}",
            run.definition_revision,
            run.state.replace('_', " ")
        )));
    for (entry, target) in &run.definition.entries {
        content = content.child(muted(format!("Entry {entry} → {target}")));
    }
    let mut order = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    fn walk(
        id: &str,
        definition: &WorkflowDefinition,
        seen: &mut std::collections::BTreeSet<String>,
        order: &mut Vec<String>,
    ) {
        if !seen.insert(id.to_owned()) {
            return;
        }
        let Some(step) = definition.steps.get(id) else {
            return;
        };
        order.push(id.to_owned());
        if let Some(next) = step.next() {
            walk(next, definition, seen, order);
        }
        if let WorkflowStep::Condition {
            then, otherwise, ..
        } = step
        {
            walk(then, definition, seen, order);
            walk(otherwise, definition, seen, order);
        }
    }
    let root = run
        .history
        .iter()
        .find_map(|h| h["step"].as_str())
        .or_else(|| run.definition.entries.get("start").map(String::as_str))
        .or_else(|| run.definition.entries.values().next().map(String::as_str));
    if let Some(root) = root {
        walk(root, &run.definition, &mut seen, &mut order);
    }
    for id in run.definition.entries.values() {
        walk(id, &run.definition, &mut seen, &mut order);
    }
    for id in run.definition.steps.keys() {
        walk(id, &run.definition, &mut seen, &mut order);
    }
    for id in &order {
        let step = &run.definition.steps[id];
        let current = run.step.as_ref() == Some(id) && run.active();
        let done = run.outputs.contains_key(id)
            || run
                .history
                .iter()
                .any(|h| h["step"] == *id && h["event"] == "completed");
        let kind = match step {
            WorkflowStep::Agent { bot, runtime, .. } => {
                if let Some(b) = bot.as_deref() {
                    format!("Agent · @{b}")
                } else if let Some(rt) = runtime.as_deref() {
                    format!("Agent · {}", crate::sessions::runtime_display_label(rt))
                } else {
                    "Agent · Default".into()
                }
            }
            WorkflowStep::Script { run, shell, .. } => {
                let sh = shell
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("bash");
                let first_line = run
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or(run);
                format!("Script ({sh}) · {first_line}")
            }
            WorkflowStep::Move { column, .. } => format!("Move to {column}"),
            WorkflowStep::Approval { title, .. } => title.clone(),
            WorkflowStep::Deliver {
                target_branch,
                strategy,
                sync_upstream,
                test_command,
                ..
            } => {
                let strat_note = match strategy {
                    MergeStrategy::Rebase => "",
                    MergeStrategy::Squash => " (squash)",
                    MergeStrategy::Merge => " (merge commit)",
                };
                let sync_note = if *sync_upstream {
                    " + sync upstream"
                } else {
                    " (local only)"
                };
                let gate_note = if test_command
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    " · tested"
                } else {
                    " · no tests"
                };
                if let Some(branch) = target_branch {
                    format!("Queue merge{strat_note} into {branch}{sync_note}{gate_note}")
                } else {
                    format!("Queue merge{strat_note}{sync_note}{gate_note}")
                }
            }
            WorkflowStep::Condition {
                then, otherwise, ..
            } => format!("Condition → {then} / {otherwise}"),
            WorkflowStep::Notify { message, .. } => format!("Notify · {message}"),
            WorkflowStep::Admit {
                agent_slot,
                max_ready,
                ..
            } => admit_label(*agent_slot, *max_ready),
            WorkflowStep::BotPost { bot, message, .. } => {
                format!("Bot post (@{bot}) · {message}")
            }
            WorkflowStep::BotAsk { bot, title, .. } => format!("Bot ask (@{bot}) · {title}"),
            WorkflowStep::Parallel { branches, .. } => {
                format!("Parallel review ({} branches)", branches.len())
            }
            WorkflowStep::Complete => "Complete".into(),
        };
        let marker = if current {
            "●"
        } else if done {
            "✓"
        } else {
            "·"
        };
        let mut row = view()
            .gap_1()
            .child(label(format!("{marker} {id} · {kind}")));
        if let WorkflowStep::Agent { instruction, .. } = step {
            row = row.child(muted(instruction.clone()));
        }
        if let Some(next) = step.next() {
            row = row.child(muted(format!("Next → {next}")));
        }
        if let WorkflowStep::Approval {
            rework: Some(to), ..
        }
        | WorkflowStep::Deliver {
            rework: Some(to), ..
        } = step
        {
            row = row.child(muted(format!("Changes requested → {to}")));
        }
        if let WorkflowStep::Script {
            on_failure: Some(to),
            ..
        } = step
        {
            row = row.child(muted(format!("On failure (once) → {to}")));
        }
        if let Some(result) = run.outputs.get(id).and_then(|r| r["message"].as_str()) {
            row = row.child(muted(result.to_owned()));
        }
        content = content.child(row);
    }
    if let Some(error) = run.error {
        content = content.child(label(error).text_color(DANGER));
    }
    content
}

fn admit_label(agent_slot: bool, max_ready: Option<u32>) -> String {
    match (agent_slot, max_ready) {
        (true, Some(k)) => format!("Wait for a free Agent (keep ≤{k} ready)"),
        (true, None) => "Wait for a free Agent".into(),
        (false, Some(k)) => format!("Plan ahead · keep ≤{k} ready"),
        (false, None) => "Admit".into(),
    }
}
