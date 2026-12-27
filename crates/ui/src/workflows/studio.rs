//! Stage-oriented visual Workflow Studio.
//!
//! Every Board column is a Stage lane generated from the YAML graph
//! (`canban_workflow_engine::stages`): an ordered pipeline of step cards plus an
//! exit. Each card is configured inline (forms are derived from its `uses`),
//! can be dragged within or across Stages, disabled, or removed. Prompts open
//! in a dialog. Structure edits go through the same draft/publish path as YAML.
use super::update_doc;
use crate::presenter::*;
use canban_types::{MergeStrategy, WorkflowColumn};
use canban_ui_kit::{tokens::*, *};
use canban_workflow_engine::{
    source::{self, Document, NEXT_COLUMN, default_step_prompt, is_default_step_prompt},
    stages::{self, Exit},
};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tint {
    Accent,
    Success,
    Attention,
    Muted,
}
impl Tint {
    fn color(self) -> AdaptiveColor {
        match self {
            Self::Accent => ACCENT.into(),
            Self::Success => SUCCESS.into(),
            Self::Attention => ATTENTION.into(),
            Self::Muted => MUTED.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParallelBranchModel {
    id: String,
    name: String,
    bot: Option<String>,
    runtime: Option<String>,
    instruction: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StepModel {
    id: String,
    /// Previous card in the lane (drop indicator anchor).
    prev: Option<String>,
    title: String,
    name: String,
    uses: String,
    icon: Icon,
    tint: Tint,
    badge: String,
    summary: String,
    enabled: bool,
    /// ("If …" / "Otherwise", is_backward_loop) when this card starts a condition branch.
    branch: Option<(String, bool)>,
    pills: Vec<String>,
    bot: Option<String>,
    runtime: Option<String>,
    instruction: String,
    default_prompt: bool,
    strategy: MergeStrategy,
    sync_upstream: bool,
    target_branch: String,
    max_conflict: u32,
    batch_size: u32,
    test_command: String,
    rework: String,
    gate_title: String,
    agent_slot: bool,
    max_ready: Option<u32>,
    message: String,
    move_column: String,
    condition: String,
    script_run: String,
    script_shell: String,
    script_workdir: String,
    script_timeout_minutes: Option<u32>,
    script_continue_on_error: bool,
    on_failure: String,
    step_max_reworks: Option<u32>,
    parallel_branches: Vec<ParallelBranchModel>,
    parallel_failure_policy: String,
    parallel_min_quorum: Option<u32>,
    env_map: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LaneModel {
    id: String,
    name: String,
    index: usize,
    last: bool,
    exit: Exit,
    exit_label: String,
    entry: bool,
    nodes: Vec<StepModel>,
}

#[derive(Clone, Debug, PartialEq, Default)]
struct GraphModel {
    has_doc: bool,
    workflow_name: String,
    workflow_id: String,
    workflow_enabled: bool,
    workflow_max_reworks: Option<u32>,
    workflow_env: BTreeMap<String, String>,
    columns: Vec<WorkflowColumn>,
    lanes: Vec<LaneModel>,
    step_count: usize,
    rework_targets: Vec<(String, String)>,
}

fn with_str<'a>(step: &'a source::Step, key: &str) -> Option<&'a str> {
    step.with.get(key).and_then(|v| v.as_str())
}

fn merged_step_env(step: &source::Step) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = step.with.get("env").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let val = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string());
            out.insert(k.clone(), val);
        }
    }
    for (k, v) in &step.env {
        out.insert(k.clone(), v.clone());
    }
    out
}

fn format_env_lines(env: &BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_env_lines(raw: &str, scope: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            anyhow::bail!("Line {} must use KEY=VALUE format", idx + 1);
        };
        out.insert(k.trim().to_owned(), v.to_owned());
    }
    canban_workflow_engine::definition::validate_env_map(&out, scope)?;
    Ok(out)
}

fn humanize_step_title(step: &source::Step, col_names: &BTreeMap<String, String>) -> String {
    if let Some(name) = step.name.as_deref().filter(|n| !n.trim().is_empty()) {
        return name.to_owned();
    }
    match (step.id.as_str(), step.kind()) {
        ("agent:plan" | "plan", "agent") => "Plan task".into(),
        ("agent:develop" | "develop" | "implement", "agent") => "Implement".into(),
        ("agent:review" | "review", "agent") => "Review".into(),
        ("agent:merge" | "merge_verify", "agent") => "Pre-merge check".into(),
        (_, "parallel") => "Parallel review".into(),
        (_, "script") => "Run script".into(),
        (_, "card.move") => {
            let target = with_str(step, "column").unwrap_or("stage");
            if target == NEXT_COLUMN {
                "Move to next stage".into()
            } else {
                format!(
                    "Move to {}",
                    col_names.get(target).map(String::as_str).unwrap_or(target)
                )
            }
        }
        (_, "approval") => "Human approval".into(),
        (_, "deliver") => "Queue merge".into(),
        ("condition:external_pr", "condition") => "External PR check".into(),
        (_, "condition") => "Condition".into(),
        (_, "admit") => {
            if step.with.get("agent_slot").and_then(|v| v.as_bool()) == Some(false) {
                "Plan-ahead limit".into()
            } else {
                "Wait for free Agent".into()
            }
        }
        (_, "notify") => "Notify".into(),
        _ => step.id.clone(),
    }
}

fn step_model(
    doc: &Document,
    step: &source::Step,
    prev: Option<String>,
    branch: Option<(String, bool)>,
    titles: &BTreeMap<String, String>,
    _col_names: &BTreeMap<String, String>,
) -> StepModel {
    let title = titles
        .get(&step.id)
        .cloned()
        .unwrap_or_else(|| step.id.clone());
    let kind = step.kind();
    let bot = with_str(step, "bot")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let runtime = if bot.is_some() {
        None
    } else {
        with_str(step, "runtime")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let raw_instruction = with_str(step, "instruction").unwrap_or("");
    let is_default = is_default_step_prompt(&step.id, raw_instruction);
    let instruction = if is_default {
        default_step_prompt(&step.id).to_owned()
    } else {
        raw_instruction.to_owned()
    };
    let strategy = with_str(step, "strategy")
        .and_then(MergeStrategy::parse)
        .unwrap_or_default();
    let sync_upstream = step
        .with
        .get("sync_upstream")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let target_branch = with_str(step, "target_branch").unwrap_or("").to_owned();
    let max_conflict = step
        .with
        .get("max_conflict_attempts")
        .and_then(|v| v.as_u64())
        .map_or(canban_types::DEFAULT_MAX_CONFLICT_ATTEMPTS, |v| v as u32);
    let batch_size = step
        .with
        .get("batch_size")
        .and_then(|v| v.as_u64())
        .map_or(canban_types::DEFAULT_MERGE_BATCH_SIZE, |v| {
            (v as u32).clamp(1, 50)
        });
    let test_command = with_str(step, "test_command").unwrap_or("").to_owned();
    let agent_slot = step
        .with
        .get("agent_slot")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let max_ready = step
        .with
        .get("max_ready")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);
    let move_column = with_str(step, "column").unwrap_or("").to_owned();
    let condition = format!(
        "{} == {}",
        with_str(step, "pointer").unwrap_or("/input"),
        step.with
            .get("equals")
            .map(|v| v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string()))
            .unwrap_or_default()
    );
    let script_run = step.script_run().unwrap_or("").to_owned();
    let script_shell = step
        .shell
        .as_deref()
        .or_else(|| with_str(step, "shell"))
        .unwrap_or("")
        .to_owned();
    let script_workdir = step
        .working_directory
        .as_deref()
        .or_else(|| with_str(step, "working_directory"))
        .unwrap_or("")
        .to_owned();
    let script_timeout_minutes = step.timeout_minutes.or_else(|| {
        step.with
            .get("timeout_minutes")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
    });
    let script_continue_on_error = step
        .continue_on_error
        .or_else(|| step.with.get("continue_on_error").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    let on_failure = step
        .on_failure
        .as_deref()
        .or_else(|| with_str(step, "on_failure"))
        .unwrap_or("")
        .to_owned();
    let step_max_reworks = step.max_reworks;
    let parallel_branches: Vec<ParallelBranchModel> = step
        .with
        .get("branches")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(idx, b)| {
                    let id = b["id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("branch_{}", idx + 1));
                    let name = b["name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| id.clone());
                    let bot = b["bot"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let runtime = if bot.is_some() {
                        None
                    } else {
                        b["runtime"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    };
                    let instruction = b["instruction"].as_str().unwrap_or("").to_owned();
                    ParallelBranchModel {
                        id,
                        name,
                        bot,
                        runtime,
                        instruction,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let parallel_failure_policy = match with_str(step, "failure_policy") {
        Some("fail_fast") => "fail_fast".to_owned(),
        _ => "allow_partial".to_owned(),
    };
    let parallel_min_quorum = step
        .with
        .get("min_quorum")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let env_map = merged_step_env(step);
    let (icon, tint, badge, summary) = match kind {
        "agent" => {
            let custom = !is_default;
            let who = if let Some(b) = bot.as_deref() {
                format!("@{b}")
            } else if let Some(rt) = runtime.as_deref() {
                crate::sessions::runtime_display_label(rt)
            } else {
                "Default".to_owned()
            };
            (
                Icon::Agent,
                Tint::Accent,
                format!("{who}{}", if custom { " · custom" } else { "" }),
                instruction
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("Run Agent task")
                    .to_owned(),
            )
        }
        "admit" => (
            Icon::History,
            Tint::Muted,
            "Gate".into(),
            match (agent_slot, max_ready) {
                (true, Some(k)) => format!("Free Agent slot · keep ≤{k} ready"),
                (true, None) => "Waits until an automatic Agent slot is free".into(),
                (false, Some(k)) => format!("Keep at most {k} ready Cards in this stage"),
                (false, None) => "Admission gate".into(),
            },
        ),
        "approval" => (
            Icon::Check,
            Tint::Attention,
            "Human gate".into(),
            with_str(step, "title")
                .filter(|s| !s.is_empty())
                .unwrap_or("Pause for human approval")
                .to_owned(),
        ),
        "deliver" => {
            let conflict_target = if let Some(b) = bot.as_deref() {
                format!("@{b}")
            } else if let Some(rt) = runtime.as_deref() {
                crate::sessions::runtime_display_label(rt)
            } else {
                "Default".to_owned()
            };
            let conflict_summary = if max_conflict == 0 {
                "conflicts → human".to_owned()
            } else {
                format!("conflicts → {conflict_target} ×{max_conflict}")
            };
            let strategy_tag = match strategy {
                MergeStrategy::Rebase => "Rebase",
                MergeStrategy::Squash => "Squash",
                MergeStrategy::Merge => "Merge",
            };
            let batch_summary = if test_command.trim().is_empty() {
                format!("batch ×{batch_size}")
            } else {
                format!("batch ×{batch_size} · tested")
            };
            (
                Icon::Branch,
                Tint::Success,
                format!(
                    "{strategy_tag} · {}",
                    if sync_upstream { "Sync" } else { "Local" }
                ),
                format!(
                    "{}{} · {batch_summary} · {conflict_summary}",
                    if target_branch.is_empty() {
                        "Project branch".to_owned()
                    } else {
                        target_branch.clone()
                    },
                    if sync_upstream {
                        " + upstream"
                    } else {
                        " (local)"
                    }
                ),
            )
        }
        "condition" => (
            Icon::Trigger,
            Tint::Attention,
            "Condition".into(),
            condition.clone(),
        ),
        "notify" => (
            Icon::Info,
            Tint::Muted,
            "Notify".into(),
            with_str(step, "message").unwrap_or("").to_owned(),
        ),
        "parallel" => {
            let branches = step
                .with
                .get("branches")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let names: Vec<String> = branches
                .iter()
                .map(|b| {
                    let bname = b["name"]
                        .as_str()
                        .or_else(|| b["id"].as_str())
                        .unwrap_or("branch");
                    if let Some(bot) = b["bot"].as_str().filter(|s| !s.trim().is_empty()) {
                        format!("{bname} · @{bot}")
                    } else if let Some(rt) = b["runtime"].as_str().filter(|s| !s.trim().is_empty())
                    {
                        format!("{bname} · {}", crate::sessions::runtime_display_label(rt))
                    } else {
                        bname.to_owned()
                    }
                })
                .collect();
            (
                Icon::Branch,
                Tint::Accent,
                format!("Read-only · {} branches", branches.len()),
                if names.is_empty() {
                    "Parallel review".into()
                } else {
                    names.join(", ")
                },
            )
        }
        "card.move" => (Icon::Forward, Tint::Accent, "Move".into(), title.clone()),
        "script" => (
            Icon::Terminal,
            Tint::Accent,
            format!(
                "Script · {}",
                if script_shell.trim().is_empty() {
                    "bash"
                } else {
                    script_shell.trim()
                }
            ),
            script_run
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("Run shell command")
                .to_owned(),
        ),
        other => (
            Icon::Info,
            Tint::Muted,
            other.to_owned(),
            "Workflow step".into(),
        ),
    };
    let mut pills = Vec::new();
    if let Some(rework) = &step.on_changes_requested {
        pills.push(format!(
            "↺ Rework → {}",
            titles
                .get(rework)
                .cloned()
                .unwrap_or_else(|| rework.clone())
        ));
    }
    if !on_failure.is_empty() {
        let cap = step.max_reworks.or(doc.max_reworks).unwrap_or(1);
        pills.push(format!(
            "↺ {} · max {cap}",
            titles
                .get(&on_failure)
                .cloned()
                .unwrap_or_else(|| on_failure.clone())
        ));
    }
    if kind == "condition"
        && let Some(cap) = step.max_reworks
    {
        pills.push(format!("↺ max {cap}"));
    }
    if script_continue_on_error {
        pills.push("Continue on error".into());
    }
    if !env_map.is_empty() {
        pills.push(format!("Env ({})", env_map.len()));
    }
    if kind == "condition" {
        for (key, mark) in [("then", "✓"), ("otherwise", "✕")] {
            if let Some(t) = with_str(step, key) {
                pills.push(format!(
                    "{mark} {} → {}",
                    if key == "then" { "Then" } else { "Else" },
                    titles.get(t).cloned().unwrap_or_else(|| t.to_owned())
                ));
            }
        }
    } else if step.next.as_deref().is_some_and(|n| {
        doc.steps
            .iter()
            .find(|s| s.id == n)
            .is_some_and(|s| s.uses == "complete")
    }) {
        pills.push("■ Ends run".into());
    }
    StepModel {
        id: step.id.clone(),
        prev,
        title,
        name: step.name.clone().unwrap_or_default(),
        uses: kind.to_owned(),
        icon,
        tint,
        badge,
        summary,
        enabled: step.enabled,
        branch,
        pills,
        default_prompt: is_default,
        bot,
        runtime,
        instruction,
        strategy,
        sync_upstream,
        target_branch,
        max_conflict,
        batch_size,
        test_command,
        rework: step.on_changes_requested.clone().unwrap_or_default(),
        gate_title: with_str(step, "title").unwrap_or("").to_owned(),
        agent_slot,
        max_ready,
        message: with_str(step, "message").unwrap_or("").to_owned(),
        move_column,
        condition,
        script_run,
        script_shell,
        script_workdir,
        script_timeout_minutes,
        script_continue_on_error,
        on_failure,
        step_max_reworks,
        parallel_branches,
        parallel_failure_policy,
        parallel_min_quorum,
        env_map,
    }
}

fn build_model(doc: &Document) -> GraphModel {
    let col_names: BTreeMap<String, String> = doc
        .columns
        .iter()
        .map(|c| (c.id.clone(), c.name.clone()))
        .collect();
    let titles: BTreeMap<String, String> = doc
        .steps
        .iter()
        .map(|s| (s.id.clone(), humanize_step_title(s, &col_names)))
        .collect();
    let views = stages::stages(doc);
    let mut step_pos: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (lane_idx, v) in views.iter().enumerate() {
        for (step_idx, id) in v.steps.iter().enumerate() {
            step_pos.insert(id.clone(), (lane_idx, step_idx));
        }
    }
    let mut branches: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for s in doc.steps.iter().filter(|s| s.kind() == "condition") {
        let cond_pos = step_pos.get(&s.id).copied();
        if let Some(t) = with_str(s, "then") {
            let is_backward =
                matches!((cond_pos, step_pos.get(t).copied()), (Some(c), Some(tp)) if tp <= c);
            branches.insert(t.to_owned(), (format!("If {}", titles[&s.id]), is_backward));
        }
        if let Some(o) = with_str(s, "otherwise") {
            let is_backward =
                matches!((cond_pos, step_pos.get(o).copied()), (Some(c), Some(tp)) if tp <= c);
            branches.insert(o.to_owned(), ("Otherwise".to_owned(), is_backward));
        }
    }
    let total = views.len();
    let lanes: Vec<LaneModel> = views
        .into_iter()
        .enumerate()
        .map(|(index, v)| {
            let nodes = v
                .steps
                .iter()
                .enumerate()
                .filter_map(|(k, id)| {
                    let step = doc.steps.iter().find(|s| &s.id == id)?;
                    Some(step_model(
                        doc,
                        step,
                        k.checked_sub(1).map(|p| v.steps[p].clone()),
                        branches.get(id).cloned(),
                        &titles,
                        &col_names,
                    ))
                })
                .collect();
            let exit_label = match &v.exit {
                Exit::Next => match doc.next_column(&v.column) {
                    Some(n) => format!("Next stage · {}", col_names.get(&n).unwrap_or(&n)),
                    None => "Next stage".into(),
                },
                Exit::Column(c) => format!("→ {}", col_names.get(c).unwrap_or(c)),
                Exit::Stay => "Stay in this column".into(),
            };
            LaneModel {
                id: v.column,
                name: v.name,
                index,
                last: index + 1 == total,
                exit: v.exit,
                exit_label,
                entry: v.entry_rule.is_some(),
                nodes,
            }
        })
        .collect();
    let step_count = lanes.iter().map(|l| l.nodes.len()).sum();
    GraphModel {
        has_doc: true,
        workflow_name: doc.name.clone(),
        workflow_id: doc.id.clone(),
        workflow_enabled: doc.enabled,
        workflow_max_reworks: doc.max_reworks,
        workflow_env: doc.env.clone(),
        columns: doc.columns.clone(),
        lanes,
        step_count,
        rework_targets: doc
            .steps
            .iter()
            .filter(|s| s.kind() == "agent")
            .map(|s| (s.id.clone(), titles[&s.id].clone()))
            .collect(),
    }
}

fn default_columns() -> Vec<WorkflowColumn> {
    [
        ("backlog", "Backlog"),
        ("develop", "Develop"),
        ("review", "Review"),
    ]
    .into_iter()
    .map(|(id, name)| WorkflowColumn {
        id: id.into(),
        name: name.into(),
    })
    .collect()
}

/// Step drag session: per-card pan values drive translation; a frame loop
/// hit-tests lanes and card midpoints to compute the drop slot.
#[derive(Clone, Copy)]
struct StepDrag {
    dragging: Signal<String>,
    target: Signal<Option<(String, Option<String>)>>,
    down: Stored<Point<Points>>,
    cards: Stored<BTreeMap<String, (String, ElementRef)>>,
    lanes: Stored<BTreeMap<String, ElementRef>>,
}
impl StepDrag {
    fn new() -> Self {
        Self {
            dragging: signal(String::new()),
            target: signal(None),
            down: stored(Point::default()),
            cards: stored(BTreeMap::new()),
            lanes: stored(BTreeMap::new()),
        }
    }
    fn press(self, event: &PressEvent, x: AnimatedValue, y: AnimatedValue) {
        if self.dragging.get_untracked().is_empty() {
            self.down.replace(event.page_position);
            x.set(0.);
            y.set(0.);
        }
    }
    fn start(self, id: String, x: AnimatedValue, y: AnimatedValue) {
        self.dragging.set(id.clone());
        spawn(async move {
            let lanes = self.lanes.get();
            let cards = self.cards.get();
            let mut lane_rects = Vec::new();
            for (lane, r) in lanes {
                if let Some(m) = r.measure().await {
                    lane_rects.push((lane, m.page.x.0, m.frame.size.width.0));
                }
            }
            let mut mids = Vec::new();
            for (cid, (lane, r)) in cards {
                if cid == id {
                    continue;
                }
                if let Some(m) = r.measure().await {
                    mids.push((lane, cid, m.page.y.0 + m.frame.size.height.0 / 2.));
                }
            }
            let origin = self.down.get();
            while self.dragging.try_get().is_some_and(|d| d == id) {
                next_frame().await;
                let dx = x.value().await;
                let dy = y.value().await;
                let (px, py) = (origin.x.0 + dx, origin.y.0 + dy);
                let target = lane_rects
                    .iter()
                    .find(|(_, lx, w)| px >= *lx && px <= lx + w)
                    .map(|(lane, _, _)| {
                        let after = mids
                            .iter()
                            .filter(|(l, _, mid)| l == lane && *mid < py)
                            .max_by(|a, b| a.2.total_cmp(&b.2))
                            .map(|(_, c, _)| c.clone());
                        (lane.clone(), after)
                    });
                if self.target.try_get().is_some_and(|t| t != target) {
                    self.target.set(target);
                }
            }
        });
    }
    fn end(self, ctx: Ctx, x: AnimatedValue, y: AnimatedValue) {
        let id = self.dragging.get_untracked();
        let target = self.target.get_untracked();
        self.dragging.set(String::new());
        self.target.set(None);
        let _ = canban_ui_kit::motion::spring(x, 0., canban_ui_kit::motion::settle_spring());
        let _ = canban_ui_kit::motion::spring(y, 0., canban_ui_kit::motion::settle_spring());
        let Some((lane, after)) = target else { return };
        if id.is_empty() || after.as_deref() == Some(id.as_str()) {
            return;
        }
        ctx.edit(move |d| {
            let after = insertion_anchor(d, &lane, after, &id);
            stages::move_step(d, &id, &lane, after.as_deref())
        });
    }
}

/// Steps cannot be inserted directly after a condition; fall back to the
/// closest earlier pipeline step (or the Stage start).
fn insertion_anchor(
    doc: &Document,
    lane: &str,
    after: Option<String>,
    moving: &str,
) -> Option<String> {
    let view = stages::stages(doc).into_iter().find(|s| s.column == lane)?;
    let list: Vec<_> = view.steps.into_iter().filter(|s| s != moving).collect();
    let mut pos = after.and_then(|a| list.iter().position(|s| *s == a))?;
    loop {
        let id = &list[pos];
        if doc
            .steps
            .iter()
            .find(|s| &s.id == id)
            .is_some_and(|s| s.uses != "condition")
        {
            return Some(id.clone());
        }
        pos = pos.checked_sub(1)?;
    }
}

#[derive(Clone, Copy)]
struct Ctx {
    ui: Ui,
    fallback: Memo<Vec<WorkflowColumn>>,
    graph: Memo<GraphModel>,
    error: Signal<String>,
    drag: StepDrag,
    prompt: Signal<String>,
    script_dialog: Signal<String>,
    env_dialog: Signal<Option<String>>,
    reworks_dialog: Signal<bool>,
    renaming: Signal<String>,
    rename_text: Signal<String>,
    adding: Signal<String>,
    confirm_delete: Signal<String>,
}
impl Ctx {
    /// Applies a structural edit atomically to the draft (normalizing first);
    /// failures leave the draft untouched and surface as a notice.
    fn edit(self, f: impl FnOnce(&mut Document) -> anyhow::Result<()>) {
        let fallback = self.fallback.get_untracked();
        let mut failure = None;
        update_doc(self.ui, |d| {
            let mut next = d.clone();
            stages::normalize(&mut next, &fallback);
            match f(&mut next) {
                Ok(()) => *d = next,
                Err(e) => failure = Some(format!("{e:#}")),
            }
        });
        self.error.set(failure.unwrap_or_default());
    }
    fn set_with(self, id: &str, key: &'static str, value: Option<Value>) {
        let id = id.to_owned();
        self.edit(move |d| stages::set_step_with(d, &id, key, value));
    }
}

pub(super) fn render(ui: Ui) -> AnyElement {
    let state = ui.workflows;
    let fallback = computed(move || {
        let project_id = ui.project.get();
        ui.snapshot.with(|s| {
            s.projects
                .iter()
                .find(|p| p.id == project_id)
                .map(|p| {
                    p.workflow
                        .stages
                        .iter()
                        .map(|st| WorkflowColumn {
                            id: st.id.clone(),
                            name: st.name.clone(),
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|cols| !cols.is_empty())
                .unwrap_or_else(default_columns)
        })
    });
    let graph = computed(move || {
        let fb = fallback.get();
        state.studio_doc.with(|opt| match opt {
            Some(doc) => {
                let mut d = doc.clone();
                stages::normalize(&mut d, &fb);
                build_model(&d)
            }
            None => GraphModel::default(),
        })
    });
    let ctx = Ctx {
        ui,
        fallback,
        graph,
        error: signal(String::new()),
        drag: StepDrag::new(),
        prompt: signal(String::new()),
        script_dialog: signal(String::new()),
        env_dialog: signal(None),
        reworks_dialog: signal(false),
        renaming: signal(String::new()),
        rename_text: signal(String::new()),
        adding: signal(String::new()),
        confirm_delete: signal(String::new()),
    };

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(when(
            move || state.selected.get().is_empty(),
            move || {
                view()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .child(muted("Choose or create a workflow"))
            },
        ))
        .child(when(
            move || !state.selected.get().is_empty() && !state.studio_error.get().is_empty(),
            move || {
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .gap_3()
                    .child(notice(
                        move || {
                            format!(
                                "YAML syntax or schema error: {}. Switch to YAML Source to fix it.",
                                state.studio_error.get()
                            )
                        },
                        Tone::Danger,
                    ))
                    .child(
                        action("Open YAML Source", Variant::Primary, move |_| {
                            state.mode.set("yaml".into());
                        })
                        .self_start(),
                    )
            },
        ))
        .child(when(
            move || {
                !state.selected.get().is_empty()
                    && state.studio_error.get().is_empty()
                    && graph.with(|g| g.has_doc)
            },
            move || {
                scroll().flex_1().min_h(px(0.)).child(
                    view()
                        .gap_3()
                        .pb_4()
                        .child(schedule_triggers_banner(ctx))
                        .child(stage_canvas(ctx)),
                )
            },
        ))
        .child(when(
            move || !ctx.prompt.get().is_empty(),
            move || prompt_dialog(ctx),
        ))
        .child(when(
            move || !ctx.script_dialog.get().is_empty(),
            move || script_editor_dialog(ctx),
        ))
        .child(when(
            move || ctx.env_dialog.get().is_some(),
            move || env_editor_dialog(ctx),
        ))
        .child(when(
            move || ctx.reworks_dialog.get(),
            move || reworks_editor_dialog(ctx),
        ))
        .into_element()
}

fn schedule_triggers_banner(ctx: Ctx) -> impl IntoElement {
    let state = ctx.ui.workflows;
    let rules = computed(move || {
        let filename = state.selected.get();
        state.studio_doc.with(|doc_opt| {
            doc_opt
                .as_ref()
                .map(|doc| {
                    doc.on
                        .iter()
                        .filter(|(_, r)| r.is_schedule())
                        .map(|(rid, r)| {
                            let cron = r.cron.clone().unwrap_or_default();
                            let desc = canban_types::cron::describe_cron(&cron);
                            let mode = if let Some(card) = &r.card {
                                format!("Card → {}", card.column.as_deref().unwrap_or("backlog"))
                            } else {
                                "Terminal Agent".into()
                            };
                            (
                                crate::schedules::schedule_key(
                                    &ctx.ui.project.get_untracked(),
                                    &filename,
                                    rid,
                                ),
                                rid.clone(),
                                cron,
                                desc,
                                mode,
                                doc.enabled && r.enabled,
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    });
    when(
        move || !rules.with(Vec::is_empty),
        move || {
            panel()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(icon_tinted(Icon::Clock, ACCENT).w(px(15.)).h(px(15.)))
                                .child(
                                    label("Scheduled Triggers").font_weight(FontWeight::SEMIBOLD),
                                ),
                        )
                        .child(compact_action(
                            "Open Schedules →",
                            Variant::Quiet,
                            move |_| {
                                let pid = ctx.ui.project.get_untracked();
                                crate::schedules::open(
                                    ctx.ui,
                                    (!pid.is_empty()).then_some(pid),
                                    None,
                                );
                            },
                        )),
                )
                .child(view().flex_row().flex_wrap().gap_2().child(each(
                    move || rules.get(),
                    |(key, _, _, _, _, _)| key.clone(),
                    move |row, _| {
                        let (key, rid, cron, desc, mode, enabled) = row.get_untracked();
                        compact_action(
                            format!(
                                "{} · {} ({}) · {}{}",
                                rid,
                                cron,
                                desc,
                                mode,
                                if enabled { "" } else { " [Paused]" }
                            ),
                            Variant::Secondary,
                            move |_| {
                                let pid = ctx.ui.project.get_untracked();
                                crate::schedules::open(
                                    ctx.ui,
                                    (!pid.is_empty()).then_some(pid),
                                    Some(key.clone()),
                                );
                            },
                        )
                    },
                )))
        },
    )
}

fn stage_canvas(ctx: Ctx) -> AnyElement {
    let state = ctx.ui.workflows;
    let graph = ctx.graph;
    let add_stage = view()
        .flex_row()
        .items_center()
        .gap_2()
        .child(field(state.new_column_name, "New stage…").w(px(140.)))
        .child(compact_action(
            "+ Add stage",
            Variant::Secondary,
            move |_| {
                let name = state.new_column_name.get_untracked();
                if name.trim().is_empty() {
                    return;
                }
                state.new_column_name.set(String::new());
                ctx.edit(move |d| {
                    // New stages go before the last column (usually Review).
                    let before =
                        (d.columns.len() > 1).then(|| d.columns.last().unwrap().id.clone());
                    stages::add_column(d, &name, before.as_deref()).map(|_| ())
                });
            },
        ));

    let lanes_row = view()
        .flex_row()
        .items_start()
        .gap_2p5()
        .flex_1()
        .child(each(
            move || graph.with(|g| g.lanes.clone()),
            |lane| lane.id.clone(),
            move |lane, _| stage_lane(ctx, lane),
        ));

    let show_workflow_name = move || {
        let selected = state.selected.get();
        let stem = selected
            .strip_suffix(".yaml")
            .or_else(|| selected.strip_suffix(".yml"))
            .unwrap_or(&selected);
        graph.with(|g| {
            let name = g.workflow_name.trim();
            !name.is_empty()
                && !name.eq_ignore_ascii_case(&selected)
                && !name.eq_ignore_ascii_case(stem)
        })
    };

    view()
        .w_full()
        .pt_3()
        .gap_3()
        .border_t_1()
        .border_color(BORDER)
        .child(
            toolbar_strip()
                .borderless()
                .wrap()
                .padding_x(0.)
                .padding_y(0.)
                .left_gap(SPACE_SM)
                .right_gap(SPACE_SM)
                .left(when(show_workflow_name, move || {
                    label(move || graph.with(|g| g.workflow_name.clone()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate()
                }))
                .left(when(
                    move || graph.with(|g| g.workflow_enabled),
                    move || status("Active", Tone::Success),
                ))
                .left(when(
                    move || graph.with(|g| !g.workflow_enabled),
                    move || status("Disabled", Tone::Neutral),
                ))
                .left(muted(move || {
                    graph.with(|g| format!("{} stages · {} steps", g.lanes.len(), g.step_count))
                }))
                .right(compact_action(
                    "+ Add schedule",
                    Variant::Secondary,
                    move |_| {
                        let sel = state.selected.get_untracked();
                        crate::schedules::add_schedule_rule_to_file(ctx.ui, &sel);
                    },
                ))
                .right(compact_action(
                    move || {
                        ctx.graph.with(|g| match g.workflow_max_reworks {
                            Some(n) if n > 0 => format!("Max {n} reworks"),
                            Some(0) => "Max 0 reworks".to_owned(),
                            _ => "Reworks".to_owned(),
                        })
                    },
                    Variant::Quiet,
                    move |_| ctx.reworks_dialog.set(true),
                ))
                .right(compact_action(
                    move || {
                        ctx.graph.with(|g| {
                            if g.workflow_env.is_empty() {
                                "Env".to_owned()
                            } else {
                                format!("Env ({})", g.workflow_env.len())
                            }
                        })
                    },
                    Variant::Secondary,
                    move |_| ctx.env_dialog.set(Some(String::new())),
                ))
                .right(add_stage),
        )
        .child(when(
            move || !ctx.error.get().is_empty(),
            move || notice(move || ctx.error.get(), Tone::Attention),
        ))
        .child(scroll().horizontal().w_full().child(lanes_row))
        .into_element()
}

fn drop_line(ctx: Ctx, lane: String, after: Option<String>) -> impl IntoElement {
    when(
        move || {
            !ctx.drag.dragging.get().is_empty()
                && ctx.drag.target.get() == Some((lane.clone(), after.clone()))
        },
        move || view().h(px(3.)).w_full().rounded_full().bg(ACCENT),
    )
}

fn stage_lane(ctx: Ctx, lane: ReadSignal<LaneModel>) -> impl IntoElement {
    let lane_id = lane.with_untracked(|l| l.id.clone());
    let lane_ref = element_ref();
    ctx.drag.lanes.with(|m| m.insert(lane_id.clone(), lane_ref));

    let (id_rename, id_confirm, id_left, id_right, id_del, id_add) = (
        lane_id.clone(),
        lane_id.clone(),
        lane_id.clone(),
        lane_id.clone(),
        lane_id.clone(),
        lane_id.clone(),
    );
    let renaming = {
        let id = lane_id.clone();
        computed(move || ctx.renaming.get() == id)
    };
    let header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .pb_1p5()
        .border_b_1()
        .border_color(BORDER)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .flex_1()
                .child(
                    view()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(RADIUS_SM))
                        .bg(SURFACE)
                        .child(
                            muted(move || format!("{}", lane.with(|l| l.index) + 1))
                                .text_size(px(11.)),
                        ),
                )
                .child(when(
                    move || !renaming.get(),
                    move || {
                        let id = id_rename.clone();
                        press_target()
                            .min_w(px(0.))
                            .accessibility_label(|| Some("Rename stage".into()))
                            .on_press(move |_: &()| {
                                ctx.rename_text.set(lane.with_untracked(|l| l.name.clone()));
                                ctx.renaming.set(id.clone());
                            })
                            .child(
                                label(move || lane.with(|l| l.name.clone()))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate(),
                            )
                    },
                ))
                .child(when(
                    move || renaming.get(),
                    move || {
                        let id = id_confirm.clone();
                        let commit = move || {
                            let name = ctx.rename_text.get_untracked();
                            let id = id.clone();
                            ctx.renaming.set(String::new());
                            ctx.edit(move |d| stages::rename_column(d, &id, &name));
                        };
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(field(ctx.rename_text, "Stage name").w(px(130.)).on_submit({
                                let commit = commit.clone();
                                move |_: &str| commit()
                            }))
                            .child(compact_action("Save", Variant::Primary, move |_| commit()))
                    },
                )),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_0p5()
                .child(when(
                    move || lane.with(|l| l.index > 0),
                    move || {
                        let id = id_left.clone();
                        compact_action("←", Variant::Quiet, move |_| {
                            let id = id.clone();
                            let to = lane.with_untracked(|l| l.index.saturating_sub(1));
                            ctx.edit(move |d| stages::move_column(d, &id, to));
                        })
                        .accessibility_label(|| Some("Move stage left".into()))
                    },
                ))
                .child(when(
                    move || lane.with(|l| !l.last),
                    move || {
                        let id = id_right.clone();
                        compact_action("→", Variant::Quiet, move |_| {
                            let id = id.clone();
                            let to = lane.with_untracked(|l| l.index + 1);
                            ctx.edit(move |d| stages::move_column(d, &id, to));
                        })
                        .accessibility_label(|| Some("Move stage right".into()))
                    },
                ))
                .child(when(
                    move || ctx.graph.with(|g| g.lanes.len() > 1),
                    move || {
                        let id = id_del.clone();
                        let confirm_id = id.clone();
                        compact_action(
                            move || {
                                if ctx.confirm_delete.get() == confirm_id {
                                    "Delete stage?"
                                } else {
                                    "×"
                                }
                            },
                            Variant::Quiet,
                            move |_| {
                                if ctx.confirm_delete.get_untracked() != id {
                                    ctx.confirm_delete.set(id.clone());
                                    return;
                                }
                                ctx.confirm_delete.set(String::new());
                                let id = id.clone();
                                ctx.edit(move |d| stages::remove_column(d, &id));
                            },
                        )
                        .accessibility_label(|| Some("Delete stage".into()))
                    },
                )),
        );

    let lane_for_nodes = lane_id.clone();
    let lane_for_end = lane_id.clone();
    let body = view()
        .gap_1p5()
        .child(when(
            move || lane.with(|l| l.nodes.is_empty()),
            move || {
                empty_state(if lane.with(|l| l.entry) {
                    "No steps"
                } else {
                    "Manual stage"
                })
            },
        ))
        .child(each(
            move || lane.with(|l| l.nodes.clone()),
            |n| n.id.clone(),
            move |node, _| step_card(ctx, node, lane_for_nodes.clone()),
        ))
        .child(dynamic(move || {
            let last = lane.with(|l| l.nodes.last().map(|n| n.id.clone()));
            drop_line(ctx, lane_for_end.clone(), last)
        }));

    let adding = {
        let id = lane_id.clone();
        computed(move || ctx.adding.get() == id)
    };
    let add_step = view()
        .gap_1p5()
        .child(compact_action(
            move || if adding.get() { "Cancel" } else { "+ Add step" },
            Variant::Quiet,
            move |_| {
                if adding.get_untracked() {
                    ctx.adding.set(String::new());
                } else {
                    ctx.adding.set(id_add.clone());
                }
            },
        ))
        .child(when(
            move || adding.get(),
            move || {
                let mut grid = view().flex_row().flex_wrap().gap_1();
                for (kind, title) in stages::TEMPLATES {
                    let kind = *kind;
                    grid = grid.child(compact_action(*title, Variant::Secondary, move |_| {
                        let lane_id = lane.with_untracked(|l| l.id.clone());
                        let after = lane.with_untracked(|l| l.nodes.last().map(|n| n.id.clone()));
                        ctx.adding.set(String::new());
                        ctx.edit(move |d| {
                            let step = stages::template(kind)
                                .ok_or_else(|| anyhow::anyhow!("Unknown step type {kind}"))?;
                            let after = insertion_anchor(d, &lane_id, after, "");
                            let id = stages::insert_step(d, &lane_id, after.as_deref(), step)?;
                            ctx.ui.workflows.selected_step.set(id);
                            Ok(())
                        });
                    }));
                }
                grid
            },
        ));

    let exit_row = exit_controls(ctx, lane);

    let lane_card = view()
        .element_ref(&lane_ref)
        .w(px(272.))
        .flex_1()
        .min_w(px(260.))
        .p_3()
        .gap_2p5()
        .rounded(px(RADIUS))
        .bg(INSET)
        .border_1()
        .border_color(move || {
            let id = lane.with(|l| l.id.clone());
            if ctx
                .drag
                .target
                .with(|t| t.as_ref().is_some_and(|(l, _)| *l == id))
            {
                ACCENT
            } else {
                CLEAR
            }
        })
        .child(header)
        .child(body)
        .child(add_step)
        .child(exit_row);

    view()
        .flex_row()
        .items_start()
        .gap_2p5()
        .flex_1()
        .min_w(px(268.))
        .child(when(
            move || lane.with(|l| l.index > 0),
            move || {
                view()
                    .pt(px(14.))
                    .items_center()
                    .child(icon(Icon::Forward).w(px(14.)).h(px(14.)).opacity(0.55))
            },
        ))
        .child(lane_card)
}

fn exit_controls(ctx: Ctx, lane: ReadSignal<LaneModel>) -> impl IntoElement {
    let pick = move |exit: Exit| {
        let id = lane.with_untracked(|l| l.id.clone());
        ctx.edit(move |d| stages::set_exit(d, &id, exit));
    };
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .pt_2()
        .border_t_1()
        .border_color(BORDER_SUBTLE)
        .child(muted("Exit").text_size(px(11.5)))
        .child(
            segmented()
                .child(when(
                    move || lane.with(|l| !l.last),
                    move || {
                        compact_segment(
                            "Next stage",
                            None,
                            move || lane.with(|l| l.exit == Exit::Next),
                            move |_| pick(Exit::Next),
                        )
                    },
                ))
                .child(when(
                    move || lane.with(|l| matches!(l.exit, Exit::Column(_))),
                    move || {
                        compact_segment(
                            lane.with_untracked(|l| l.exit_label.clone()),
                            None,
                            || true,
                            |_| {},
                        )
                    },
                ))
                .child(compact_segment(
                    "Stay",
                    None,
                    move || lane.with(|l| l.exit == Exit::Stay),
                    move |_| pick(Exit::Stay),
                )),
        )
}

fn step_card(ctx: Ctx, node: ReadSignal<StepModel>, lane_id: String) -> impl IntoElement {
    let state = ctx.ui.workflows;
    let id = node.with_untracked(|n| n.id.clone());
    let reference = element_ref();
    ctx.drag
        .cards
        .with(|m| m.insert(id.clone(), (lane_id.clone(), reference)));
    let x = animated_value(0.);
    let y = animated_value(0.);
    let expanded = {
        let id = id.clone();
        computed(move || state.selected_step.get() == id)
    };
    let lifted = {
        let id = id.clone();
        computed(move || ctx.drag.dragging.get() == id)
    };
    let (id_press, id_drag, id_toggle) = (id.clone(), id.clone(), id.clone());
    let prev = node.with_untracked(|n| n.prev.clone());

    let handle = view()
        .px_0p5()
        .py_1()
        .rounded(px(RADIUS_SM))
        .cursor_pointer()
        .hover(|s| s.bg(INSET))
        .label("Drag to reorder or move to another stage")
        .child(icon(Icon::Grip).w(px(12.)).h(px(12.)).opacity(0.7))
        .pan_values(Some(&x), Some(&y))
        .on_press_down(move |e: &PressEvent| ctx.drag.press(e, x, y))
        .on_pan_start(move |_: &PanEvent| ctx.drag.start(id_drag.clone(), x, y))
        .on_pan_end(move |_: &PanEvent| ctx.drag.end(ctx, x, y));

    let title_button = press_target()
        .flex_1()
        .min_w(px(0.))
        .accessibility_label(move || Some(node.with(|n| format!("Configure {}", n.title)).into()))
        .on_press(move |_: &()| {
            if expanded.get_untracked() {
                state.selected_step.set(String::new());
            } else {
                state.selected_step.set(id_press.clone());
            }
        })
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .child(
                    icon_tinted(node.with_untracked(|n| n.icon), move || {
                        node.with(|n| n.tint.color())
                    })
                    .w(px(14.))
                    .h(px(14.))
                    .flex_shrink_0(),
                )
                .child(
                    label(move || node.with(|n| n.title.clone()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate()
                        .min_w(px(0.))
                        .flex_1(),
                ),
        );

    let toggle = compact_action(
        move || {
            if node.with(|n| n.enabled) {
                "On"
            } else {
                "Off"
            }
        },
        Variant::Quiet,
        move |_| {
            let id = id_toggle.clone();
            let enabled = !node.with_untracked(|n| n.enabled);
            ctx.edit(move |d| stages::set_step_enabled(d, &id, enabled));
        },
    );

    let card = view()
        .element_ref(&reference)
        .w_full()
        .p_2p5()
        .gap_1p5()
        .rounded(px(RADIUS_MD))
        .bg(move || if expanded.get() { SELECTED } else { SURFACE })
        .border_1()
        .border_color(move || {
            if expanded.get() || lifted.get() {
                ACCENT
            } else {
                CLEAR
            }
        })
        .opacity(move || {
            if lifted.get() {
                0.85_f32
            } else if node.with(|n| n.enabled) {
                1.0
            } else {
                0.55
            }
        })
        .bind_translate_x(&x)
        .bind_translate_y(&y)
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap_1()
                .child(handle)
                .child(title_button)
                .child(toggle),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .child(badge(move || node.with(|n| n.badge.clone()))),
        )
        .child(
            muted(move || {
                node.with(|n| {
                    if n.enabled {
                        n.summary.clone()
                    } else {
                        format!("Disabled · skipped · {}", n.summary)
                    }
                })
            })
            .text_size(px(12.))
            .truncate()
            .w_full()
            .min_w(px(0.)),
        )
        .child(when(
            move || node.with(|n| !n.pills.is_empty()),
            move || {
                view().flex_row().flex_wrap().gap_1().child(each(
                    move || node.with(|n| n.pills.clone()),
                    |p| p.clone(),
                    move |pill, _| {
                        view()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(RADIUS_SM))
                            .bg(INSET)
                            .child(
                                label(move || pill.get())
                                    .text_size(px(11.))
                                    .text_color(MUTED),
                            )
                    },
                ))
            },
        ))
        .child(when(
            move || expanded.get(),
            move || step_settings(ctx, node),
        ));

    view()
        .w_full()
        .gap_1()
        .child(drop_line(ctx, lane_id, prev))
        .child(when(
            move || node.with(|n| n.branch.is_some()),
            move || {
                muted(move || {
                    node.with(|n| match &n.branch {
                        Some((lbl, true)) => format!("{lbl} ↺"),
                        Some((lbl, false)) => format!("{lbl} ↓"),
                        None => String::new(),
                    })
                })
                .text_size(px(11.))
            },
        ))
        .child(card)
}

fn setting_row(title: &'static str, control: impl IntoElement) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1p5()
        .child(muted(title).text_size(px(12.)))
        .child(control)
}

/// Text input bound to one step value; commits on every edit after mount.
fn text_setting(
    ctx: Ctx,
    id: String,
    initial: String,
    placeholder: &'static str,
    apply: impl Fn(Ctx, &str, String) + Copy + 'static,
) -> impl IntoElement {
    let value = signal(initial);
    let mounted = stored(false);
    effect(move || {
        let v = value.get();
        if !mounted.replace(true) {
            return;
        }
        apply(ctx, &id, v);
    });
    field(value, placeholder).flex_1().min_w(px(140.))
}

fn choice<T: Clone + PartialEq + 'static>(
    options: Vec<(String, T)>,
    current: impl Fn() -> T + Copy + 'static,
    pick: impl Fn(T) + Clone + 'static,
) -> impl IntoElement {
    let mut seg = segmented();
    for (title, value) in options {
        let (sel, chosen) = (value.clone(), value);
        let pick = pick.clone();
        seg = seg.child(compact_segment(
            title,
            None,
            move || current() == sel,
            move |_| pick(chosen.clone()),
        ));
    }
    seg
}

fn step_settings(ctx: Ctx, node: ReadSignal<StepModel>) -> AnyElement {
    let ui = ctx.ui;
    let model = node.get_untracked();
    let id = model.id.clone();
    let mut form = view().gap_2().pt_1p5().border_t_1().border_color(BORDER);

    form = form.child(setting_row(
        "Name",
        text_setting(
            ctx,
            id.clone(),
            model.name.clone(),
            "Display name",
            |ctx, id, v| {
                let id = id.to_owned();
                ctx.edit(move |d| stages::set_step_name(d, &id, Some(v)));
            },
        ),
    ));

    let rework = {
        let id = id.clone();
        move || {
            let id = id.clone();
            dynamic(move || {
                let targets = ctx.graph.with(|g| g.rework_targets.clone());
                let mut options = vec![("None".to_owned(), String::new())];
                options.extend(targets.into_iter().map(|(tid, title)| (title, tid)));
                let id = id.clone();
                setting_row(
                    "Rework →",
                    choice(
                        options,
                        move || node.with(|n| n.rework.clone()),
                        move |t: String| {
                            let id = id.clone();
                            ctx.edit(move |d| {
                                stages::set_rework(d, &id, Some(t).filter(|t| !t.is_empty()))
                            });
                        },
                    ),
                )
            })
        }
    };

    match model.uses.as_str() {
        "agent" => {
            let pid = id.clone();
            form = form
                .child(target_picker(ui, ctx, node, pid, "Target"))
                .child(
                    view().p_2().rounded(px(RADIUS)).bg(INSET).child(
                        muted(move || {
                            node.with(|n| {
                                n.instruction.lines().take(4).collect::<Vec<_>>().join("\n")
                            })
                        })
                        .text_size(px(12.)),
                    ),
                )
                .child({
                    let (open_id, env_id, reset_id) = (id.clone(), id.clone(), id.clone());
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_1()
                        .child(compact_action(
                            "Edit prompt…",
                            Variant::Primary,
                            move |_| ctx.prompt.set(open_id.clone()),
                        ))
                        .child(compact_action(
                            move || {
                                node.with(|n| {
                                    if n.env_map.is_empty() {
                                        "Step env…".to_owned()
                                    } else {
                                        format!("Step env ({})…", n.env_map.len())
                                    }
                                })
                            },
                            Variant::Secondary,
                            move |_| ctx.env_dialog.set(Some(env_id.clone())),
                        ))
                        .child(when(
                            move || node.with(|n| !n.default_prompt),
                            move || {
                                let reset_id = reset_id.clone();
                                compact_action("Reset to default", Variant::Secondary, move |_| {
                                    ctx.set_with(&reset_id, "instruction", None);
                                })
                            },
                        ))
                        .child(when(
                            move || node.with(|n| n.default_prompt),
                            move || status("Default prompt", Tone::Neutral),
                        ))
                });
        }
        "script" => {
            let (open_id, env_id, shell_id, timeout_id, coe_id, fail_id) = (
                id.clone(),
                id.clone(),
                id.clone(),
                id.clone(),
                id.clone(),
                id.clone(),
            );
            form = form
                .child(
                    view().p_2().rounded(px(RADIUS)).bg(INSET).child(
                        muted(move || {
                            node.with(|n| {
                                let preview =
                                    n.script_run.lines().take(4).collect::<Vec<_>>().join("\n");
                                if preview.trim().is_empty() {
                                    "Empty script command".to_owned()
                                } else {
                                    preview
                                }
                            })
                        })
                        .text_size(px(12.)),
                    ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_1()
                        .child(compact_action(
                            "Edit script…",
                            Variant::Primary,
                            move |_| ctx.script_dialog.set(open_id.clone()),
                        ))
                        .child(compact_action(
                            move || {
                                node.with(|n| {
                                    if n.env_map.is_empty() {
                                        "Step env…".to_owned()
                                    } else {
                                        format!("Step env ({})…", n.env_map.len())
                                    }
                                })
                            },
                            Variant::Secondary,
                            move |_| ctx.env_dialog.set(Some(env_id.clone())),
                        )),
                )
                .child(dynamic(move || {
                    let current = node.with(|n| n.script_shell.clone());
                    let mut options = vec![
                        ("bash (default)".to_owned(), String::new()),
                        ("sh".to_owned(), "sh".to_owned()),
                        ("zsh".to_owned(), "zsh".to_owned()),
                        ("python3".to_owned(), "python3".to_owned()),
                    ];
                    if !current.is_empty() && !options.iter().any(|(_, v)| v == &current) {
                        options.push((current.clone(), current));
                    }
                    let shell_id = shell_id.clone();
                    setting_row(
                        "Shell",
                        choice(
                            options,
                            move || node.with(|n| n.script_shell.clone()),
                            move |sh: String| {
                                let sid = shell_id.clone();
                                ctx.edit(move |d| {
                                    stages::set_script_shell(
                                        d,
                                        &sid,
                                        Some(sh).filter(|s| !s.is_empty()),
                                    )
                                });
                            },
                        ),
                    )
                }))
                .child(setting_row(
                    "Working dir",
                    text_setting(
                        ctx,
                        id.clone(),
                        model.script_workdir.clone(),
                        "Worktree root (e.g. crates/ui)",
                        |ctx, sid, v| {
                            let sid = sid.to_owned();
                            ctx.edit(move |d| {
                                stages::set_script_working_directory(d, &sid, Some(v))
                            });
                        },
                    ),
                ))
                .child(dynamic(move || {
                    let current = node.with(|n| n.script_timeout_minutes);
                    let mut values = vec![5u32, 15, 30];
                    if let Some(m) = current
                        && !values.contains(&m)
                    {
                        values.push(m);
                        values.sort_unstable();
                    }
                    let mut options = vec![("60m".to_owned(), None)];
                    options.extend(values.into_iter().map(|m| (format!("{m}m"), Some(m))));
                    let tid = timeout_id.clone();
                    setting_row(
                        "Timeout",
                        choice(
                            options,
                            move || node.with(|n| n.script_timeout_minutes),
                            move |mins: Option<u32>| {
                                let tid = tid.clone();
                                ctx.edit(move |d| {
                                    stages::set_script_timeout_minutes(d, &tid, mins)
                                });
                            },
                        ),
                    )
                }))
                .child(setting_row(
                    "Continue on error",
                    choice(
                        vec![("Off".to_owned(), false), ("On".to_owned(), true)],
                        move || node.with(|n| n.script_continue_on_error),
                        move |coe| {
                            let cid = coe_id.clone();
                            ctx.edit(move |d| stages::set_script_continue_on_error(d, &cid, coe));
                        },
                    ),
                ))
                .child(dynamic(move || {
                    let targets = ctx.graph.with(|g| g.rework_targets.clone());
                    let mut options = vec![("Pause for human".to_owned(), String::new())];
                    options.extend(targets.into_iter().map(|(tid, title)| (title, tid)));
                    let fid = fail_id.clone();
                    setting_row(
                        "On failure →",
                        choice(
                            options,
                            move || node.with(|n| n.on_failure.clone()),
                            move |t: String| {
                                let fid = fid.clone();
                                ctx.edit(move |d| {
                                    stages::set_on_failure(
                                        d,
                                        &fid,
                                        Some(t).filter(|t| !t.is_empty()),
                                    )
                                });
                            },
                        ),
                    )
                }))
                .child(step_max_reworks_row(ctx, node, id.clone()));
        }
        "admit" => {
            let (slot_id, ready_id) = (id.clone(), id.clone());
            form = form
                .child(setting_row(
                    "Wait for free Agent",
                    choice(
                        vec![("On".into(), true), ("Off".into(), false)],
                        move || node.with(|n| n.agent_slot),
                        move |on| {
                            let id = slot_id.clone();
                            let ready = node.with_untracked(|n| n.max_ready);
                            ctx.edit(move |d| {
                                stages::set_step_with(
                                    d,
                                    &id,
                                    "agent_slot",
                                    (!on).then_some(json!(false)),
                                )?;
                                // A gate needs at least one condition.
                                if !on && ready.is_none() {
                                    stages::set_step_with(
                                        d,
                                        &id,
                                        "max_ready",
                                        Some(json!(source::DEFAULT_BACKLOG_MAX_READY)),
                                    )?;
                                }
                                Ok(())
                            });
                        },
                    ),
                ))
                .child(dynamic(move || {
                    let current = node.with(|n| n.max_ready);
                    let mut values = vec![1u32, 2, 3, 5];
                    if let Some(k) = current
                        && !values.contains(&k)
                    {
                        values.push(k);
                        values.sort_unstable();
                    }
                    let mut options = vec![("Off".to_owned(), None)];
                    options.extend(values.into_iter().map(|k| (k.to_string(), Some(k))));
                    let id = ready_id.clone();
                    setting_row(
                        "Keep ≤K ready in stage",
                        choice(
                            options,
                            move || node.with(|n| n.max_ready),
                            move |k: Option<u32>| {
                                let id = id.clone();
                                let slot = node.with_untracked(|n| n.agent_slot);
                                ctx.edit(move |d| {
                                    stages::set_step_with(
                                        d,
                                        &id,
                                        "max_ready",
                                        k.map(|k| json!(k)),
                                    )?;
                                    if k.is_none() && !slot {
                                        stages::set_step_with(d, &id, "agent_slot", None)?;
                                    }
                                    Ok(())
                                });
                            },
                        ),
                    )
                }));
        }
        "deliver" => {
            let (strategy_id, sync_id, batch_id, conflict_id, pid) =
                (id.clone(), id.clone(), id.clone(), id.clone(), id.clone());
            form = form
                .child(setting_row(
                    "Strategy",
                    choice(
                        vec![
                            ("Rebase".into(), MergeStrategy::Rebase),
                            ("Squash".into(), MergeStrategy::Squash),
                            ("Merge".into(), MergeStrategy::Merge),
                        ],
                        move || node.with(|n| n.strategy),
                        move |s| {
                            ctx.set_with(
                                &strategy_id,
                                "strategy",
                                (s != MergeStrategy::Rebase).then(|| json!(s)),
                            )
                        },
                    ),
                ))
                .child(setting_row(
                    "Upstream",
                    choice(
                        vec![("Merge & sync".into(), true), ("Local only".into(), false)],
                        move || node.with(|n| n.sync_upstream),
                        move |on| ctx.set_with(&sync_id, "sync_upstream", Some(json!(on))),
                    ),
                ))
                .child(setting_row(
                    "Target branch",
                    text_setting(
                        ctx,
                        id.clone(),
                        model.target_branch.clone(),
                        "Project default (e.g. main)",
                        |ctx, id, v| {
                            let v = v.trim().to_owned();
                            ctx.set_with(id, "target_branch", (!v.is_empty()).then(|| json!(v)));
                        },
                    ),
                ))
                .child(setting_row(
                    "Batch size",
                    choice(
                        vec![
                            ("×1".into(), 1u32),
                            ("×3".into(), 3),
                            ("×5".into(), 5),
                            ("×10".into(), 10),
                        ],
                        move || node.with(|n| n.batch_size),
                        move |k| {
                            ctx.set_with(
                                &batch_id,
                                "batch_size",
                                (k != canban_types::DEFAULT_MERGE_BATCH_SIZE).then(|| json!(k)),
                            )
                        },
                    ),
                ))
                .child(setting_row(
                    "Test command",
                    text_setting(
                        ctx,
                        id.clone(),
                        model.test_command.clone(),
                        "Optional (skip tests when empty)",
                        |ctx, id, v| {
                            let v = v.trim().to_owned();
                            ctx.set_with(id, "test_command", (!v.is_empty()).then(|| json!(v)));
                        },
                    ),
                ))
                .child(setting_row(
                    "Conflict retries",
                    choice(
                        vec![
                            ("Off".into(), 0u32),
                            ("×1".into(), 1),
                            ("×3".into(), 3),
                            ("×5".into(), 5),
                        ],
                        move || node.with(|n| n.max_conflict),
                        move |k| {
                            ctx.set_with(
                                &conflict_id,
                                "max_conflict_attempts",
                                (k != canban_types::DEFAULT_MAX_CONFLICT_ATTEMPTS)
                                    .then(|| json!(k)),
                            )
                        },
                    ),
                ))
                .child(dynamic(move || {
                    if node.with(|n| n.max_conflict == 0) {
                        return view().into_element();
                    }
                    target_picker(ui, ctx, node, pid.clone(), "Conflict target").into_element()
                }))
                .child(rework());
        }
        "approval" => {
            form = form
                .child(setting_row(
                    "Message",
                    text_setting(
                        ctx,
                        id.clone(),
                        model.gate_title.clone(),
                        "Human approval is required",
                        |ctx, id, v| ctx.set_with(id, "title", Some(json!(v))),
                    ),
                ))
                .child(rework());
        }
        "notify" => {
            form = form.child(setting_row(
                "Message",
                text_setting(
                    ctx,
                    id.clone(),
                    model.message.clone(),
                    "Notification text",
                    |ctx, id, v| ctx.set_with(id, "message", Some(json!(v))),
                ),
            ));
        }
        "card.move" => {
            let mid = id.clone();
            form = form.child(dynamic(move || {
                let mut options = vec![("Next stage".to_owned(), NEXT_COLUMN.to_owned())];
                options.extend(
                    ctx.graph
                        .with(|g| g.columns.clone())
                        .into_iter()
                        .map(|c| (c.name, c.id)),
                );
                let mid = mid.clone();
                setting_row(
                    "Move to",
                    choice(
                        options,
                        move || node.with(|n| n.move_column.clone()),
                        move |c: String| ctx.set_with(&mid, "column", Some(json!(c))),
                    ),
                )
            }));
        }
        "condition" => {
            form = form
                .child(step_max_reworks_row(ctx, node, id.clone()))
                .child(muted(move || {
                    node.with(|n| format!("When {} · edit branches in YAML", n.condition))
                }));
        }
        "parallel" => {
            form = form.child(parallel_settings(ui, ctx, node, id.clone()));
        }
        _ => {}
    }

    let del_id = id.clone();
    form.child(
        view()
            .flex_row()
            .flex_wrap()
            .gap_1()
            .child(compact_action("Delete step", Variant::Danger, move |_| {
                let id = del_id.clone();
                ui.workflows.selected_step.set(String::new());
                ctx.edit(move |d| stages::remove_step(d, &id).map(|_| ()));
            }))
            .child(compact_action("Edit in YAML", Variant::Quiet, move |_| {
                ui.workflows.mode.set("yaml".into())
            })),
    )
    .into_element()
}

fn step_max_reworks_row(
    ctx: Ctx,
    node: ReadSignal<StepModel>,
    step_id: String,
) -> impl IntoElement {
    dynamic(move || {
        let wf_default = ctx.graph.with(|g| g.workflow_max_reworks);
        let current = node.with(|n| n.step_max_reworks);
        let default_label = match wf_default {
            Some(n) => format!("Default ({n})"),
            None => "Default".to_owned(),
        };
        let mut values = vec![0u32, 1, 2, 3, 5];
        if let Some(m) = current
            && !values.contains(&m)
        {
            values.push(m);
            values.sort_unstable();
        }
        let mut options = vec![(default_label, None)];
        options.extend(values.into_iter().map(|m| (m.to_string(), Some(m))));
        let sid = step_id.clone();
        setting_row(
            "Max reworks",
            choice(
                options,
                move || node.with(|n| n.step_max_reworks),
                move |val: Option<u32>| {
                    let sid = sid.clone();
                    ctx.edit(move |d| stages::set_step_max_reworks(d, &sid, val));
                },
            ),
        )
    })
}

fn sanitize_branch_id(name: &str, existing: &[String]) -> String {
    let mut base: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    base = base.trim_matches('-').to_owned();
    if base.is_empty() {
        base = "branch".to_owned();
    }
    if !existing.iter().any(|e| e == &base) {
        return base;
    }
    for n in 2..=99 {
        let cand = format!("{base}-{n}");
        if !existing.iter().any(|e| e == &cand) {
            return cand;
        }
    }
    format!("{base}-x")
}

fn mutate_parallel_branches(ctx: Ctx, step_id: &str, f: impl FnOnce(&mut Vec<Value>) + 'static) {
    let sid = step_id.to_owned();
    ctx.edit(move |d| {
        let Some(step) = d.steps.iter_mut().find(|s| s.id == sid) else {
            anyhow::bail!("Unknown step {sid}");
        };
        let mut branches = step
            .with
            .get("branches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        f(&mut branches);
        let len = branches.len() as u32;
        step.with.insert("branches".into(), Value::Array(branches));
        if let Some(q) = step.with.get("min_quorum").and_then(Value::as_u64)
            && q as u32 > len
        {
            if len == 0 {
                step.with.remove("min_quorum");
            } else {
                step.with.insert("min_quorum".into(), json!(len));
            }
        }
        Ok(())
    });
}

fn parallel_settings(
    ui: Ui,
    ctx: Ctx,
    node: ReadSignal<StepModel>,
    step_id: String,
) -> impl IntoElement {
    let policy_id = step_id.clone();
    let quorum_id = step_id.clone();
    let fail_id = step_id.clone();
    let add_id = step_id.clone();
    let branches_step_id = step_id.clone();

    let target_options = computed(move || {
        let proj = ui.current_project();
        let proj_id = proj.as_ref().map(|p| p.id.as_str());
        let bots = ui
            .bots
            .get()
            .into_iter()
            .filter(|b| {
                b.enabled
                    && (b.scope != canban_types::BotScope::Project
                        || proj_id.is_none()
                        || b.scope_id.as_deref() == proj_id)
            })
            .map(|b| {
                let mark = crate::runtimes::agent_icon(&b.acp_agent);
                (b.id, b.slug, b.name, mark)
            })
            .collect::<Vec<_>>();
        let runtimes = ui
            .runtimes
            .get()
            .into_iter()
            .filter(|prof| prof.enabled && !prof.is_identity())
            .map(|prof| {
                let (mark, _, _) = crate::runtimes::effective_provider(&prof, proj.as_ref());
                let title = prof
                    .name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| crate::sessions::runtime_display_label(&prof.id));
                (prof.id, title, mark)
            })
            .collect::<Vec<_>>();
        (bots, runtimes)
    });

    view()
        .gap_2()
        .child(setting_row(
            "On branch failure",
            choice(
                vec![
                    ("Allow partial".to_owned(), "allow_partial".to_owned()),
                    ("Fail fast".to_owned(), "fail_fast".to_owned()),
                ],
                move || node.with(|n| n.parallel_failure_policy.clone()),
                move |policy: String| {
                    ctx.set_with(
                        &policy_id,
                        "failure_policy",
                        (policy != "allow_partial").then(|| json!(policy)),
                    );
                },
            ),
        ))
        .child(dynamic(move || {
            let count = node.with(|n| n.parallel_branches.len()).max(1) as u32;
            let mut options = vec![("All".to_owned(), None)];
            for q in 1..=count {
                options.push((q.to_string(), Some(q)));
            }
            let qid = quorum_id.clone();
            setting_row(
                "Min quorum",
                choice(
                    options,
                    move || node.with(|n| n.parallel_min_quorum),
                    move |q: Option<u32>| {
                        ctx.set_with(&qid, "min_quorum", q.map(|v| json!(v)));
                    },
                ),
            )
        }))
        .child(dynamic(move || {
            let targets = ctx.graph.with(|g| g.rework_targets.clone());
            let mut options = vec![("Pause for human".to_owned(), String::new())];
            options.extend(targets.into_iter().map(|(tid, title)| (title, tid)));
            let fid = fail_id.clone();
            setting_row(
                "On failure →",
                choice(
                    options,
                    move || node.with(|n| n.on_failure.clone()),
                    move |t: String| {
                        let fid = fid.clone();
                        ctx.edit(move |d| {
                            stages::set_on_failure(d, &fid, Some(t).filter(|t| !t.is_empty()))
                        });
                    },
                ),
            )
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .pt_1()
                .border_t_1()
                .border_color(BORDER_SUBTLE)
                .child(
                    muted(move || {
                        format!("Branches ({})", node.with(|n| n.parallel_branches.len()))
                    })
                    .text_size(px(12.)),
                )
                .child(
                    compact_action("+ Add branch", Variant::Secondary, move |_| {
                        mutate_parallel_branches(ctx, &add_id, move |branches| {
                            if branches.len() >= canban_types::MAX_PARALLEL_BRANCHES {
                                return;
                            }
                            let existing: Vec<String> = branches
                                .iter()
                                .filter_map(|b| b["id"].as_str().map(str::to_owned))
                                .collect();
                            let num = branches.len() + 1;
                            let name = format!("Reviewer {num}");
                            let id = sanitize_branch_id(&name, &existing);
                            branches.push(json!({
                                "id": id,
                                "name": name,
                                "instruction": "Review for correctness, edge cases, and regressions."
                            }));
                        });
                    })
                    .disabled(move || {
                        node.with(|n| {
                            n.parallel_branches.len() >= canban_types::MAX_PARALLEL_BRANCHES
                        })
                    }),
                ),
        )
        .child({
            let branch_ids = computed(move || {
                node.with(|n| {
                    n.parallel_branches
                        .iter()
                        .map(|b| b.id.clone())
                        .collect::<Vec<_>>()
                })
            });
            dynamic(move || {
                let ids = branch_ids.get();
                let branches = node.with_untracked(|n| n.parallel_branches.clone());
                let (bots, runtimes) = target_options.get();
                let total = ids.len();
                let mut list = view().gap_2();
                for (idx, branch_id) in ids.into_iter().enumerate() {
                    let branch = branches.get(idx).cloned().unwrap_or(ParallelBranchModel {
                        id: branch_id.clone(),
                        name: branch_id.clone(),
                        bot: None,
                        runtime: None,
                        instruction: String::new(),
                    });
                    let sid_name = branches_step_id.clone();
                    let sid_focus = branches_step_id.clone();
                    let sid_rm = branches_step_id.clone();
                    let name_val = signal(branch.name.clone());
                    let name_mounted = stored(false);
                    effect(move || {
                        let v = name_val.get();
                        if !name_mounted.replace(true) {
                            return;
                        }
                        let sid = sid_name.clone();
                        mutate_parallel_branches(ctx, &sid, move |list| {
                            if let Some(obj) = list.get_mut(idx).and_then(Value::as_object_mut) {
                                let trimmed = v.trim();
                                if trimmed.is_empty() {
                                    obj.remove("name");
                                } else {
                                    obj.insert("name".into(), json!(trimmed));
                                }
                            }
                        });
                    });

                    let focus_val = signal(branch.instruction.clone());
                    let focus_mounted = stored(false);
                    effect(move || {
                        let v = focus_val.get();
                        if !focus_mounted.replace(true) {
                            return;
                        }
                        let sid = sid_focus.clone();
                        mutate_parallel_branches(ctx, &sid, move |list| {
                            if let Some(obj) = list.get_mut(idx).and_then(Value::as_object_mut) {
                                obj.insert("instruction".into(), json!(v));
                            }
                        });
                    });

                    let mut seg = view().flex_row().flex_wrap().gap_1();
                    let sid_def = branches_step_id.clone();
                    seg = seg.child(compact_segment(
                        "Default",
                        Some(Icon::Agent),
                        move || {
                            node.with(|n| {
                                n.parallel_branches
                                    .get(idx)
                                    .is_some_and(|b| b.bot.is_none() && b.runtime.is_none())
                            })
                        },
                        move |_| {
                            mutate_parallel_branches(ctx, &sid_def, move |list| {
                                if let Some(obj) = list.get_mut(idx).and_then(Value::as_object_mut)
                                {
                                    obj.remove("bot");
                                    obj.remove("runtime");
                                }
                            });
                        },
                    ));
                    for (bot_id, bot_slug, bot_name, mark) in &bots {
                        let sid_b = branches_step_id.clone();
                        let chosen_slug = bot_slug.clone();
                        let match_slug = bot_slug.clone();
                        let match_id = bot_id.clone();
                        seg = seg.child(compact_segment(
                            format!("{bot_name} (@{bot_slug})"),
                            Some(*mark),
                            move || {
                                node.with(|n| {
                                    n.parallel_branches.get(idx).is_some_and(|b| {
                                        b.bot.as_deref() == Some(match_slug.as_str())
                                            || b.bot.as_deref() == Some(match_id.as_str())
                                    })
                                })
                            },
                            move |_| {
                                let val = chosen_slug.clone();
                                mutate_parallel_branches(ctx, &sid_b, move |list| {
                                    if let Some(obj) =
                                        list.get_mut(idx).and_then(Value::as_object_mut)
                                    {
                                        obj.remove("runtime");
                                        obj.insert("bot".into(), json!(val));
                                    }
                                });
                            },
                        ));
                    }
                    for (rt_id, rt_title, mark) in &runtimes {
                        let sid_r = branches_step_id.clone();
                        let chosen_rt = rt_id.clone();
                        let match_rt = rt_id.clone();
                        seg = seg.child(compact_segment(
                            rt_title.clone(),
                            Some(*mark),
                            move || {
                                node.with(|n| {
                                    n.parallel_branches.get(idx).is_some_and(|b| {
                                        b.bot.is_none()
                                            && b.runtime.as_deref() == Some(match_rt.as_str())
                                    })
                                })
                            },
                            move |_| {
                                let val = chosen_rt.clone();
                                mutate_parallel_branches(ctx, &sid_r, move |list| {
                                    if let Some(obj) =
                                        list.get_mut(idx).and_then(Value::as_object_mut)
                                    {
                                        obj.remove("bot");
                                        obj.insert("runtime".into(), json!(val));
                                    }
                                });
                            },
                        ));
                    }

                    let mut head_row = view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(field(name_val, "Branch name").flex_1().min_w(px(100.)));
                    if total > 1 {
                        head_row = head_row.child(compact_action(
                            "Remove",
                            Variant::Quiet,
                            move |_| {
                                mutate_parallel_branches(ctx, &sid_rm, move |list| {
                                    if idx < list.len() && list.len() > 1 {
                                        list.remove(idx);
                                    }
                                });
                            },
                        ));
                    }

                    let mut branch_block = view().gap_1p5();
                    if idx > 0 {
                        branch_block = branch_block
                            .pt_2()
                            .border_t_1()
                            .border_color(BORDER_SUBTLE);
                    }
                    branch_block = branch_block
                        .child(head_row)
                        .child(seg)
                        .child(field(focus_val, "Review focus").w_full());
                    list = list.child(branch_block);
                }
                list
            })
        })
}

fn target_picker(
    ui: Ui,
    ctx: Ctx,
    node: ReadSignal<StepModel>,
    step_id: String,
    heading_label: &'static str,
) -> impl IntoElement {
    let options = computed(move || {
        let proj = ui.current_project();
        let proj_id = proj.as_ref().map(|p| p.id.as_str());
        let bots = ui
            .bots
            .get()
            .into_iter()
            .filter(|b| {
                b.enabled
                    && (b.scope != canban_types::BotScope::Project
                        || proj_id.is_none()
                        || b.scope_id.as_deref() == proj_id)
            })
            .map(|b| {
                let mark = crate::runtimes::agent_icon(&b.acp_agent);
                (b.id, b.slug, b.name, mark)
            })
            .collect::<Vec<_>>();
        let runtimes = ui
            .runtimes
            .get()
            .into_iter()
            .filter(|prof| prof.enabled && !prof.is_identity())
            .map(|prof| {
                let (mark, _, _) = crate::runtimes::effective_provider(&prof, proj.as_ref());
                let title = prof
                    .name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| crate::sessions::runtime_display_label(&prof.id));
                (prof.id, title, mark)
            })
            .collect::<Vec<_>>();
        (bots, runtimes)
    });
    dynamic(move || {
        let (bots, runtimes) = options.get();
        let mut seg = view().flex_row().flex_wrap().gap_1();
        let sid_def = step_id.clone();
        seg = seg.child(compact_segment(
            "Default",
            Some(Icon::Agent),
            move || node.with(|n| n.bot.is_none() && n.runtime.is_none()),
            move |_| {
                let sid = sid_def.clone();
                ctx.edit(move |d| {
                    stages::set_step_with(d, &sid, "bot", None)?;
                    stages::set_step_with(d, &sid, "runtime", None)
                });
            },
        ));
        for (bot_id, bot_slug, bot_name, mark) in bots {
            let sid = step_id.clone();
            let chosen_slug = bot_slug.clone();
            let match_slug = bot_slug.clone();
            let match_id = bot_id.clone();
            seg = seg.child(compact_segment(
                format!("{bot_name} (@{bot_slug})"),
                Some(mark),
                move || {
                    node.with(|n| {
                        n.bot.as_deref() == Some(match_slug.as_str())
                            || n.bot.as_deref() == Some(match_id.as_str())
                    })
                },
                move |_| {
                    let sid = sid.clone();
                    let val = chosen_slug.clone();
                    ctx.edit(move |d| {
                        stages::set_step_with(d, &sid, "runtime", None)?;
                        stages::set_step_with(d, &sid, "bot", Some(json!(val)))
                    });
                },
            ));
        }
        for (rt_id, rt_title, mark) in runtimes {
            let sid = step_id.clone();
            let chosen_rt = rt_id.clone();
            let match_rt = rt_id.clone();
            seg = seg.child(compact_segment(
                rt_title,
                Some(mark),
                move || {
                    node.with(|n| {
                        n.bot.is_none() && n.runtime.as_deref() == Some(match_rt.as_str())
                    })
                },
                move |_| {
                    let sid = sid.clone();
                    let val = chosen_rt.clone();
                    ctx.edit(move |d| {
                        stages::set_step_with(d, &sid, "bot", None)?;
                        stages::set_step_with(d, &sid, "runtime", Some(json!(val)))
                    });
                },
            ));
        }
        view()
            .gap_1()
            .child(muted(heading_label).text_size(px(12.)))
            .child(seg)
    })
}

fn prompt_dialog(ctx: Ctx) -> impl IntoElement {
    let id = ctx.prompt.get_untracked();
    let model = ctx.graph.with_untracked(|g| {
        g.lanes
            .iter()
            .flat_map(|l| l.nodes.iter())
            .find(|n| n.id == id)
            .cloned()
    });
    let Some(model) = model else {
        ctx.prompt.set(String::new());
        return view().into_element();
    };
    let text = signal(model.instruction.clone());
    let editor = canban_ui_kit::markdown::MarkdownInput::new();
    let close = move || ctx.prompt.set(String::new());
    let save_id = id.clone();
    let reset_id = id.clone();
    let target_badge = if let Some(b) = model.bot.as_deref() {
        format!("@{b}")
    } else if let Some(rt) = model.runtime.as_deref() {
        crate::sessions::runtime_display_label(rt)
    } else {
        "Default".to_owned()
    };
    super::workflow_dialog(
        view()
            .flex_1()
            .min_h(px(0.))
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(icon(Icon::Agent))
                    .child(heading(format!("Prompt · {}", model.title)))
                    .child(badge(target_badge))
                    .child(view().flex_1())
                    .child(chrome_button(
                        Icon::Close,
                        "Close prompt editor",
                        move |_| close(),
                    )),
            )
            .child(
                view()
                    .flex_1()
                    .min_h(px(240.))
                    .bg(INSET)
                    .rounded(px(RADIUS))
                    .p_2()
                    .child(
                        editor
                            .source(
                                text,
                                "Step Prompt",
                                "Write the step instruction for the Agent…",
                            )
                            .size_full(),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(action("Reset to default", Variant::Secondary, move |_| {
                        text.set(default_step_prompt(&reset_id).to_owned())
                    }))
                    .child(view().flex_1())
                    .child(action("Cancel", Variant::Quiet, move |_| close()))
                    .child(action("Apply", Variant::Primary, move |_| {
                        let value = text.get_untracked();
                        let next_val =
                            (!is_default_step_prompt(&save_id, &value)).then(|| json!(value));
                        ctx.set_with(&save_id, "instruction", next_val);
                        close();
                    })),
            ),
        close,
    )
    .into_element()
}

fn script_editor_dialog(ctx: Ctx) -> impl IntoElement {
    let id = ctx.script_dialog.get_untracked();
    let model = ctx.graph.with_untracked(|g| {
        g.lanes
            .iter()
            .flat_map(|l| l.nodes.iter())
            .find(|n| n.id == id)
            .cloned()
    });
    let Some(model) = model else {
        ctx.script_dialog.set(String::new());
        return view().into_element();
    };
    let text = signal(model.script_run.clone());
    let editor = canban_ui_kit::markdown::MarkdownInput::new();
    let close = move || ctx.script_dialog.set(String::new());
    let save_id = id.clone();
    super::workflow_dialog(
        view()
            .flex_1()
            .min_h(px(0.))
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(icon(Icon::Terminal))
                    .child(heading(format!("Script · {}", model.title)))
                    .child(badge(model.badge.clone()))
                    .child(view().flex_1())
                    .child(chrome_button(
                        Icon::Close,
                        "Close script editor",
                        move |_| close(),
                    )),
            )
            .child(
                muted("Runs in the Card worktree; writes exported vars to $CANBAN_ENV and step outputs to $CANBAN_OUTPUT.")
                    .text_size(px(12.)),
            )
            .child(
                view()
                    .flex_1()
                    .min_h(px(240.))
                    .bg(INSET)
                    .rounded(px(RADIUS))
                    .p_2()
                    .child(
                        editor
                            .source(text, "Script command", "Write shell or script commands…")
                            .size_full(),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(view().flex_1())
                    .child(action("Cancel", Variant::Quiet, move |_| close()))
                    .child(action("Apply", Variant::Primary, move |_| {
                        let value = text.get_untracked();
                        let sid = save_id.clone();
                        ctx.edit(move |d| stages::set_script_run(d, &sid, value));
                        close();
                    })),
            ),
        close,
    )
    .into_element()
}

fn env_editor_dialog(ctx: Ctx) -> impl IntoElement {
    let Some(target) = ctx.env_dialog.get_untracked() else {
        return view().into_element();
    };
    let is_workflow = target.is_empty();
    let (title_text, initial_env) = if is_workflow {
        ctx.graph
            .with_untracked(|g| ("Workflow environment".to_owned(), g.workflow_env.clone()))
    } else {
        let found = ctx.graph.with_untracked(|g| {
            g.lanes
                .iter()
                .flat_map(|l| l.nodes.iter())
                .find(|n| n.id == target)
                .cloned()
        });
        let Some(model) = found else {
            ctx.env_dialog.set(None);
            return view().into_element();
        };
        (format!("Step env · {}", model.title), model.env_map)
    };
    let text = signal(format_env_lines(&initial_env));
    let parse_error = signal(String::new());
    let editor = canban_ui_kit::markdown::MarkdownInput::new();
    let close = move || ctx.env_dialog.set(None);

    let open_insert_menu = move |_: &()| {
        use nsh_core::element::desktop::{MenuItem, popup_menu};
        let ui_ref = ctx.ui;
        let (global_meta, project_meta) = ui_ref.snapshot.with_untracked(|s| {
            let pid = ui_ref.project.get_untracked();
            (s.global_env.clone(), s.project_env(&pid))
        });

        let mut choices: Vec<(String, String, String)> = Vec::new();
        for (k, meta) in &project_meta {
            match meta {
                canban_types::EnvEntryMeta::Secret { .. } => choices.push((
                    format!("{k} (Project Secret)"),
                    k.clone(),
                    format!("${{{{ secrets.{k} }}}}"),
                )),
                canban_types::EnvEntryMeta::Plain { .. } => choices.push((
                    format!("{k} (Project Var)"),
                    k.clone(),
                    format!("${{{{ vars.{k} }}}}"),
                )),
                canban_types::EnvEntryMeta::Unset => {}
            }
        }
        for (k, meta) in &global_meta {
            if project_meta.contains_key(k) {
                continue;
            }
            match meta {
                canban_types::EnvEntryMeta::Secret { .. } => choices.push((
                    format!("{k} (Global Secret)"),
                    k.clone(),
                    format!("${{{{ secrets.{k} }}}}"),
                )),
                canban_types::EnvEntryMeta::Plain { .. } => choices.push((
                    format!("{k} (Global Var)"),
                    k.clone(),
                    format!("${{{{ vars.{k} }}}}"),
                )),
                canban_types::EnvEntryMeta::Unset => {}
            }
        }

        ui_ref.spawn(async move {
            if choices.is_empty() {
                popup_menu(vec![MenuItem::new(
                    "No Secrets or Vars configured yet (Settings → Environment & Secrets or Project → Agents)",
                )])
                .await;
                return;
            }
            let items: Vec<MenuItem> = choices
                .into_iter()
                .map(|(label, key, expr)| {
                    MenuItem::new(label).on_select(move || {
                        text.update(|s| {
                            if !s.is_empty() && !s.ends_with('\n') {
                                s.push('\n');
                            }
                            s.push_str(&format!("{key}={expr}"));
                        });
                        parse_error.set(String::new());
                    })
                })
                .collect();
            popup_menu(items).await;
        });
    };

    super::workflow_dialog(
        view()
            .flex_1()
            .min_h(px(0.))
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(icon(Icon::Terminal))
                    .child(heading(title_text))
                    .child(view().flex_1())
                    .child(chrome_button(
                        Icon::Close,
                        "Close environment editor",
                        move |_| close(),
                    )),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        muted(
                            "One KEY=VALUE per line. Supports ${{ secrets.KEY }} and ${{ vars.KEY }} references.",
                        )
                        .text_size(px(12.)),
                    )
                    .child(compact_action(
                        "Insert Secret / Var ▾",
                        Variant::Secondary,
                        open_insert_menu,
                    )),
            )
            .child(when(
                move || !parse_error.get().is_empty(),
                move || notice(move || parse_error.get(), Tone::Danger),
            ))
            .child(
                view()
                    .flex_1()
                    .min_h(px(220.))
                    .bg(INSET)
                    .rounded(px(RADIUS))
                    .p_2()
                    .child(
                        editor
                            .source(
                                text,
                                "Environment (KEY=VALUE per line)",
                                "CI=1\nAPI_KEY=${{ secrets.OPENAI_API_KEY }}",
                            )
                            .size_full(),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(action("Clear all", Variant::Secondary, move |_| {
                        text.set(String::new());
                        parse_error.set(String::new());
                    }))
                    .child(view().flex_1())
                    .child(action("Cancel", Variant::Quiet, move |_| close()))
                    .child(action("Apply", Variant::Primary, move |_| {
                        let scope = if is_workflow { "workflow" } else { "step" };
                        match parse_env_lines(&text.get_untracked(), scope) {
                            Ok(env_map) => {
                                parse_error.set(String::new());
                                let tid = target.clone();
                                ctx.edit(move |d| {
                                    if is_workflow {
                                        stages::set_workflow_env(d, env_map)
                                    } else {
                                        stages::set_step_env(d, &tid, env_map)
                                    }
                                });
                                close();
                            }
                            Err(e) => parse_error.set(format!("{e:#}")),
                        }
                    })),
            ),
        close,
    )
    .into_element()
}

fn reworks_editor_dialog(ctx: Ctx) -> impl IntoElement {
    let close = move || ctx.reworks_dialog.set(false);
    super::workflow_dialog(
        view()
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(icon(Icon::Refresh))
                    .child(heading("Max reworks"))
                    .child(view().flex_1())
                    .child(chrome_button(
                        Icon::Close,
                        "Close max reworks editor",
                        move |_| close(),
                    )),
            )
            .child(dynamic(move || {
                let current = ctx.graph.with(|g| g.workflow_max_reworks);
                let mut values = vec![0u32, 1, 2, 3, 5, 8];
                if let Some(m) = current
                    && !values.contains(&m)
                {
                    values.push(m);
                    values.sort_unstable();
                }
                let mut options = vec![("Off".to_owned(), None)];
                options.extend(values.into_iter().map(|m| (m.to_string(), Some(m))));
                setting_row(
                    "Workflow default",
                    choice(
                        options,
                        move || ctx.graph.with(|g| g.workflow_max_reworks),
                        move |val: Option<u32>| {
                            ctx.edit(move |d| stages::set_workflow_max_reworks(d, val));
                        },
                    ),
                )
            }))
            .child(view().flex_row().justify_end().gap_2().child(action(
                "Done",
                Variant::Primary,
                move |_| close(),
            ))),
        close,
    )
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(edit: impl FnOnce(&mut Document)) -> GraphModel {
        let mut doc =
            source::default_document("delivery:test", canban_types::WorkspaceSettings::default());
        stages::normalize(&mut doc, &[]);
        edit(&mut doc);
        build_model(&doc)
    }

    #[test]
    fn lanes_are_generated_from_the_workflow_graph() {
        let g = model(|_| {});
        assert_eq!(
            g.lanes.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            ["backlog", "develop", "review"]
        );
        assert!(g.lanes[0].nodes.is_empty());
        assert_eq!(g.lanes[0].exit, Exit::Stay);
        assert_eq!(g.lanes[1].nodes.len(), 1, "the exit move is not a card");
        assert_eq!(g.lanes[1].exit, Exit::Next);
        assert_eq!(g.lanes[1].exit_label, "Next stage · Review");
        let review: Vec<_> = g.lanes[2].nodes.iter().map(|n| n.uses.as_str()).collect();
        assert_eq!(review, ["condition", "approval", "deliver"]);
        assert_eq!(
            g.lanes[2].nodes[1].branch,
            Some(("If External PR check".to_owned(), false))
        );
        assert_eq!(
            g.lanes[2].nodes[2].branch,
            Some(("Otherwise".to_owned(), false))
        );
        assert!(g.lanes[2].last);
    }

    #[test]
    fn custom_columns_and_disabled_steps_render_without_special_cases() {
        let g = model(|d| {
            stages::add_column(d, "QA", Some("review")).unwrap();
            let id =
                stages::insert_step(d, "qa", None, stages::template("review").unwrap()).unwrap();
            stages::set_exit(d, "qa", Exit::Next).unwrap();
            stages::set_step_enabled(d, &id, false).unwrap();
        });
        let qa = g.lanes.iter().find(|l| l.id == "qa").unwrap();
        assert_eq!(qa.nodes.len(), 1);
        assert!(!qa.nodes[0].enabled);
        assert_eq!(qa.exit_label, "Next stage · Review");
        // Develop's relative exit now points at QA.
        assert_eq!(g.lanes[1].exit_label, "Next stage · QA");
    }

    #[test]
    fn insertion_anchor_skips_conditions() {
        let mut doc =
            source::default_document("delivery:test", canban_types::WorkspaceSettings::default());
        stages::normalize(&mut doc, &[]);
        assert_eq!(
            insertion_anchor(&doc, "review", Some("condition:external_pr".into()), ""),
            None
        );
        assert_eq!(
            insertion_anchor(&doc, "review", Some("deliver:review".into()), ""),
            Some("deliver:review".into())
        );
    }

    #[test]
    fn script_shorthand_and_uses_script_render_with_env_and_failure_pills() {
        let shorthand = r#"schema: 6
id: wf-script-studio
name: Script Studio
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  develop:
    event: card.column_entered
    start_at: check
    match:
      column: develop
env:
  CI: "1"
steps:
  - id: check
    stage: develop
    run: |
      cargo test --workspace
    shell: zsh
    continue_on_error: true
    on_failure: agent:develop
    env:
      RUST_LOG: debug
  - id: agent:develop
    name: Implement
    stage: develop
    uses: agent
    with:
      env:
        AGENT_FLAG: "true"
  - id: __end
    uses: complete
"#;
        let mut doc = source::parse(shorthand).unwrap();
        stages::normalize(&mut doc, &[]);
        let g = build_model(&doc);
        assert_eq!(g.workflow_env.get("CI").map(String::as_str), Some("1"));
        let dev_lane = g.lanes.iter().find(|l| l.id == "develop").unwrap();
        let script_node = dev_lane.nodes.iter().find(|n| n.id == "check").unwrap();
        assert_eq!(script_node.uses, "script");
        assert_eq!(script_node.icon, Icon::Terminal);
        assert_eq!(script_node.badge, "Script · zsh");
        assert_eq!(script_node.summary, "cargo test --workspace");
        assert_eq!(script_node.on_failure, "agent:develop");
        assert!(script_node.script_continue_on_error);
        assert!(script_node.pills.iter().any(|p| p == "Continue on error"));
        assert!(script_node.pills.iter().any(|p| p == "Env (1)"));
        assert!(
            script_node
                .pills
                .iter()
                .any(|p| p.contains("max 1") && p.contains("Implement"))
        );

        let agent_node = dev_lane
            .nodes
            .iter()
            .find(|n| n.id == "agent:develop")
            .unwrap();
        assert_eq!(
            agent_node.env_map.get("AGENT_FLAG").map(String::as_str),
            Some("true")
        );
        assert!(agent_node.pills.iter().any(|p| p == "Env (1)"));

        let parsed = parse_env_lines("CI=1\n# comment\n\nRUST_LOG=info\n", "test").unwrap();
        assert_eq!(parsed.get("CI").map(String::as_str), Some("1"));
        assert_eq!(parsed.get("RUST_LOG").map(String::as_str), Some("info"));
        assert!(parse_env_lines("NO_EQUALS", "test").is_err());
        assert_eq!(format_env_lines(&parsed), "CI=1\nRUST_LOG=info");
    }
}
