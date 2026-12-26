use anyhow::{Result, ensure};
use canban_types::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

pub fn validate_env_map(env: &BTreeMap<String, String>, scope: &str) -> Result<()> {
    for (k, v) in env {
        ensure!(
            canban_types::is_valid_env_key(k),
            "Invalid environment variable name `{k}` in {scope}"
        );
        ensure!(
            !v.contains('\0'),
            "Environment variable `{k}` in {scope} cannot contain NUL bytes"
        );
        validate_env_expressions(v, k, scope)?;
    }
    Ok(())
}

/// Validate `${{ ... }}` expressions inside workflow/step `env:` values.
/// Only `${{ secrets.<KEY> }}` and `${{ vars.<KEY> }}` are supported.
pub fn validate_env_expressions(value: &str, key: &str, scope: &str) -> Result<()> {
    let mut rest = value;
    while let Some(start) = rest.find("${{") {
        let after_open = &rest[start + 3..];
        let Some(end) = after_open.find("}}") else {
            anyhow::bail!("Unclosed `${{{{` expression in environment variable `{key}` in {scope}");
        };
        let expr = after_open[..end].trim();
        let (ns, target_key) = expr.split_once('.').ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid expression `${{{{ {expr} }}}}` in `{key}` ({scope}); expected `secrets.<KEY>` or `vars.<KEY>`"
            )
        })?;
        let ns = ns.trim();
        let target_key = target_key.trim();
        ensure!(
            matches!(ns, "secrets" | "vars"),
            "Unsupported expression namespace `{ns}` in `{key}` ({scope}); expected `secrets` or `vars`"
        );
        ensure!(
            canban_types::is_valid_env_key(target_key),
            "Invalid variable name `{target_key}` in `${{{{ {expr} }}}}` (`{key}`, {scope})"
        );
        rest = &after_open[end + 2..];
    }
    Ok(())
}

pub fn env_value_references_secret(raw: &str) -> bool {
    let mut rest = raw;
    while let Some(start) = rest.find("${{") {
        let after_open = &rest[start + 3..];
        let Some(end) = after_open.find("}}") else {
            break;
        };
        let expr = after_open[..end].trim();
        if let Some((ns, _)) = expr.split_once('.')
            && ns.trim() == "secrets"
        {
            return true;
        }
        rest = &after_open[end + 2..];
    }
    false
}

/// Expand `${{ vars.KEY }}` and `${{ secrets.KEY }}` inside a workflow/step `env:` value.
/// Returns `(expanded_value, skipped_secret_keys_when_untrusted)`.
pub fn expand_env_templates(
    raw: &str,
    vars: &BTreeMap<String, String>,
    secrets: &BTreeMap<String, String>,
    allow_secrets: bool,
) -> (String, Vec<String>) {
    let mut out = String::with_capacity(raw.len());
    let mut skipped = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 3..];
        let Some(end) = after_open.find("}}") else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let expr = after_open[..end].trim();
        if let Some((ns, target)) = expr.split_once('.') {
            let ns = ns.trim();
            let target = target.trim();
            match ns {
                "vars" => {
                    if let Some(val) = vars.get(target) {
                        out.push_str(val);
                    }
                }
                "secrets" => {
                    if allow_secrets {
                        if let Some(val) = secrets.get(target) {
                            out.push_str(val);
                        }
                    } else if !skipped.iter().any(|s| s == target) {
                        skipped.push(target.to_owned());
                    }
                }
                _ => {
                    out.push_str(&rest[start..start + 3 + end + 2]);
                }
            }
        } else {
            out.push_str(&rest[start..start + 3 + end + 2]);
        }
        rest = &after_open[end + 2..];
    }
    out.push_str(rest);
    (out, skipped)
}

pub fn validate_definition(
    flow: &WorkflowDefinition,
    columns: &[String],
    bots: &[String],
    runtimes: &[String],
) -> Result<()> {
    ensure!(
        !flow.id.trim().is_empty() && !flow.name.trim().is_empty(),
        "Workflow id/name required"
    );
    ensure!(
        !flow.entries.is_empty() && !flow.steps.is_empty(),
        "Workflow needs entries and steps"
    );
    ensure!(
        flow.steps.len() <= 256 && (1..=1000).contains(&flow.max_steps),
        "Workflow size/step limit exceeded"
    );
    if let Some(mr) = flow.max_reworks {
        ensure!(
            mr <= MAX_REWORKS_LIMIT,
            "Workflow max_reworks must be between 0 and {MAX_REWORKS_LIMIT}"
        );
    }
    ensure!(
        !flow.workspace.sync_base || flow.workspace.create_worktree,
        "sync_base requires create_worktree"
    );
    validate_env_map(&flow.env, "workflow")?;
    let mut declared_cols = BTreeSet::new();
    for col in &flow.columns {
        ensure!(
            !col.id.trim().is_empty() && !col.name.trim().is_empty(),
            "Workflow column id and name are required"
        );
        ensure!(
            col.id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
            "Invalid workflow column id {}",
            col.id
        );
        ensure!(
            declared_cols.insert(col.id.clone()),
            "Duplicate workflow column {}",
            col.id
        );
    }
    let effective_columns: Vec<String> = if flow.columns.is_empty() {
        columns.to_vec()
    } else {
        flow.columns.iter().map(|c| c.id.clone()).collect()
    };
    for (entry, target) in &flow.entries {
        ensure!(
            !entry.is_empty() && flow.steps.contains_key(target),
            "Invalid entry {entry}: {target}"
        );
    }
    for (id, step) in &flow.steps {
        ensure!(!id.is_empty(), "Empty step ID");
        let mut targets = Vec::new();
        if let Some(next) = step.next() {
            targets.push(next);
        }
        match step {
            WorkflowStep::Agent {
                bot,
                runtime,
                instruction,
                env,
                ..
            } => {
                ensure!(!instruction.trim().is_empty(), "Empty instruction at {id}");
                ensure!(
                    !(bot.is_some() && runtime.is_some()),
                    "Step {id} cannot specify both `bot` and `runtime`"
                );
                validate_env_map(env, &format!("step {id}"))?;
                if let Some(b) = bot {
                    ensure!(bots.contains(b), "Unknown bot @{b} at {id}");
                }
                if let Some(rt) = runtime {
                    ensure!(runtimes.contains(rt), "Unknown runtime '{rt}' at {id}");
                }
            }
            WorkflowStep::Script {
                run,
                shell,
                working_directory,
                timeout_minutes,
                timeout_seconds,
                env,
                on_failure,
                max_reworks,
                ..
            } => {
                if let Some(mr) = max_reworks {
                    ensure!(
                        *mr <= MAX_REWORKS_LIMIT,
                        "max_reworks must be between 0 and {MAX_REWORKS_LIMIT} at {id}"
                    );
                }
                ensure!(
                    !run.trim().is_empty(),
                    "Script needs a `run` command at {id}"
                );
                validate_env_map(env, &format!("step {id}"))?;
                if let Some(sh) = shell {
                    ensure!(
                        !sh.trim().is_empty()
                            && !sh.contains('\n')
                            && !sh.contains('\r')
                            && !sh.contains('\0'),
                        "Invalid `shell` at {id}"
                    );
                }
                if let Some(wd) = working_directory {
                    ensure!(!wd.trim().is_empty(), "Empty `working_directory` at {id}");
                    ensure!(
                        !wd.starts_with('/') && !wd.starts_with('\\') && !wd.starts_with('~'),
                        "working_directory must be relative to the Card workspace at {id}"
                    );
                    let path = Path::new(wd);
                    ensure!(
                        !path.is_absolute()
                            && path.components().all(|c| {
                                !matches!(
                                    c,
                                    Component::ParentDir
                                        | Component::RootDir
                                        | Component::Prefix(_)
                                )
                            }),
                        "working_directory cannot escape the Card workspace at {id}"
                    );
                }
                if let Some(mins) = timeout_minutes {
                    ensure!(
                        (1..=1440).contains(mins),
                        "timeout_minutes must be between 1 and 1440 at {id}"
                    );
                }
                if let Some(secs) = timeout_seconds {
                    ensure!(
                        (1..=86_400).contains(secs),
                        "timeout_seconds must be between 1 and 86400 at {id}"
                    );
                }
                if let Some(to) = on_failure {
                    ensure!(
                        flow.steps.contains_key(to),
                        "Unknown on_failure target {to} at {id}"
                    );
                }
            }
            WorkflowStep::Move { column, .. } => {
                ensure!(
                    effective_columns.contains(column),
                    "Unknown column {column} at {id}"
                )
            }
            WorkflowStep::Approval { title, rework, .. } => {
                ensure!(!title.trim().is_empty(), "Approval needs title at {id}");
                if let Some(to) = rework {
                    ensure!(flow.steps.contains_key(to), "Unknown rework target {to}");
                }
            }
            WorkflowStep::Deliver {
                bot,
                runtime,
                batch_size,
                test_command,
                rework,
                ..
            } => {
                ensure!(
                    !(bot.is_some() && runtime.is_some()),
                    "Step {id} cannot specify both `bot` and `runtime`"
                );
                if let Some(b) = bot {
                    ensure!(bots.contains(b), "Unknown bot @{b} at {id}");
                }
                if let Some(rt) = runtime {
                    ensure!(runtimes.contains(rt), "Unknown runtime '{rt}' at {id}");
                }
                ensure!(
                    (1..=50).contains(batch_size),
                    "batch_size must be between 1 and 50 at {id}"
                );
                if let Some(cmd) = test_command {
                    ensure!(
                        !cmd.trim().is_empty(),
                        "test_command must be non-empty when set at {id}"
                    );
                }
                if let Some(to) = rework {
                    ensure!(flow.steps.contains_key(to), "Unknown rework target {to}");
                }
            }
            WorkflowStep::Admit {
                agent_slot,
                max_ready,
                ..
            } => {
                ensure!(
                    max_ready.is_none_or(|k| (1..=100).contains(&k)),
                    "max_ready must be between 1 and 100 at {id}"
                );
                ensure!(
                    *agent_slot || max_ready.is_some(),
                    "Admit needs agent_slot or max_ready at {id}"
                );
            }
            WorkflowStep::Condition {
                pointer,
                then,
                otherwise,
                max_reworks,
                ..
            } => {
                ensure!(
                    pointer.is_empty() || pointer.starts_with('/'),
                    "Condition requires a JSON pointer at {id}"
                );
                if let Some(mr) = max_reworks {
                    ensure!(
                        *mr <= MAX_REWORKS_LIMIT,
                        "max_reworks must be between 0 and {MAX_REWORKS_LIMIT} at {id}"
                    );
                }
                targets.extend([then.as_str(), otherwise.as_str()]);
            }
            WorkflowStep::Parallel {
                mode,
                min_quorum,
                timeout_seconds,
                branches,
                on_failure,
                ..
            } => {
                ensure!(
                    *mode == ParallelMode::ReadOnly,
                    "Parallel step {id} only supports mode: read_only"
                );
                ensure!(
                    (1..=MAX_PARALLEL_BRANCHES).contains(&branches.len()),
                    "Parallel step {id} must declare between 1 and {MAX_PARALLEL_BRANCHES} branches"
                );
                ensure!(
                    (1..=3_600).contains(timeout_seconds),
                    "Parallel step {id} timeout_seconds must be between 1 and 3600"
                );
                if let Some(q) = min_quorum {
                    ensure!(
                        (1..=branches.len() as u32).contains(q),
                        "Parallel step {id} min_quorum must be between 1 and {}",
                        branches.len()
                    );
                }
                if let Some(to) = on_failure {
                    ensure!(
                        flow.steps.contains_key(to),
                        "Unknown on_failure target {to} at {id}"
                    );
                }
                let mut seen_branches = BTreeSet::new();
                for branch in branches {
                    ensure!(
                        !branch.id.trim().is_empty()
                            && branch
                                .id
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
                        "Invalid parallel branch id `{}` at {id}",
                        branch.id
                    );
                    ensure!(
                        seen_branches.insert(branch.id.as_str()),
                        "Duplicate parallel branch id `{}` at {id}",
                        branch.id
                    );
                    ensure!(
                        !branch.instruction.trim().is_empty(),
                        "Empty instruction in parallel branch `{}` at {id}",
                        branch.id
                    );
                    ensure!(
                        !(branch.bot.is_some() && branch.runtime.is_some()),
                        "Parallel branch `{}` at {id} cannot specify both `bot` and `runtime`",
                        branch.id
                    );
                    validate_env_map(&branch.env, &format!("parallel branch {id}/{}", branch.id))?;
                    if let Some(b) = &branch.bot {
                        ensure!(
                            bots.contains(b),
                            "Unknown bot @{b} in parallel branch `{}` at {id}",
                            branch.id
                        );
                    }
                    if let Some(rt) = &branch.runtime {
                        ensure!(
                            runtimes.contains(rt),
                            "Unknown runtime '{rt}' in parallel branch `{}` at {id}",
                            branch.id
                        );
                    }
                }
            }
            WorkflowStep::BotPost { message, .. } => {
                ensure!(
                    !message.trim().is_empty(),
                    "BotPost needs a `message` at {id}"
                );
            }
            WorkflowStep::BotAsk {
                title,
                message,
                options,
                timeout_seconds,
                on_timeout,
                default_choice,
                ..
            } => {
                ensure!(!title.trim().is_empty(), "BotAsk needs a `title` at {id}");
                ensure!(
                    !message.trim().is_empty(),
                    "BotAsk needs a `message` at {id}"
                );
                ensure!(
                    !options.is_empty(),
                    "BotAsk needs at least one option at {id}"
                );
                let mut opt_ids = BTreeSet::new();
                for opt in options {
                    ensure!(
                        !opt.id.trim().is_empty() && !opt.label.trim().is_empty(),
                        "BotAsk option id and label must be non-empty at {id}"
                    );
                    ensure!(
                        opt_ids.insert(opt.id.as_str()),
                        "Duplicate BotAsk option id `{}` at {id}",
                        opt.id
                    );
                }
                if let Some(secs) = timeout_seconds {
                    ensure!(
                        (1..=604_800).contains(secs),
                        "timeout_seconds must be between 1 and 604800 at {id}"
                    );
                }
                if let Some(to) = on_timeout {
                    ensure!(
                        flow.steps.contains_key(to),
                        "Unknown on_timeout target {to} at {id}"
                    );
                }
                if let Some(choice) = default_choice {
                    ensure!(
                        opt_ids.contains(choice.as_str()),
                        "default_choice `{choice}` must match one of the BotAsk options at {id}"
                    );
                }
            }
            _ => {}
        }
        for to in targets {
            ensure!(flow.steps.contains_key(to), "Unknown target {to} at {id}");
        }
    }
    // Every elementary cycle in the forward graph must be cut by at least one
    // `WorkflowStep::Condition` with `max_reworks` (step-level or workflow-level)
    // and a forward exit leaving the strongly connected component.
    let _ = find_guarded_rework_edges(flow)?;
    Ok(())
}

/// Computes all guarded rework edges `(condition_step_id, is_then_branch)` using Tarjan's SCC
/// algorithm and rejects any forward cycle not cut by a `Condition` with `max_reworks`.
pub fn find_guarded_rework_edges(flow: &WorkflowDefinition) -> Result<BTreeSet<(String, bool)>> {
    struct Tarjan<'a> {
        flow: &'a WorkflowDefinition,
        index: usize,
        indices: BTreeMap<&'a str, usize>,
        lowlink: BTreeMap<&'a str, usize>,
        stack: Vec<&'a str>,
        on_stack: BTreeSet<&'a str>,
        sccs: Vec<Vec<&'a str>>,
    }

    fn forward_targets(step: &WorkflowStep) -> Vec<(&str, Option<bool>)> {
        match step {
            WorkflowStep::Condition {
                then, otherwise, ..
            } => vec![
                (then.as_str(), Some(true)),
                (otherwise.as_str(), Some(false)),
            ],
            other => other.next().map(|to| vec![(to, None)]).unwrap_or_default(),
        }
    }

    fn strongconnect<'a>(v: &'a str, st: &mut Tarjan<'a>) {
        st.indices.insert(v, st.index);
        st.lowlink.insert(v, st.index);
        st.index += 1;
        st.stack.push(v);
        st.on_stack.insert(v);

        if let Some(step) = st.flow.steps.get(v) {
            for (w, _) in forward_targets(step) {
                if !st.flow.steps.contains_key(w) {
                    continue;
                }
                if !st.indices.contains_key(w) {
                    strongconnect(w, st);
                    let lw = st.lowlink[w];
                    let lv = st.lowlink.get_mut(v).unwrap();
                    if lw < *lv {
                        *lv = lw;
                    }
                } else if st.on_stack.contains(w) {
                    let iw = st.indices[w];
                    let lv = st.lowlink.get_mut(v).unwrap();
                    if iw < *lv {
                        *lv = iw;
                    }
                }
            }
        }

        if st.lowlink[v] == st.indices[v] {
            let mut scc = Vec::new();
            while let Some(w) = st.stack.pop() {
                st.on_stack.remove(w);
                scc.push(w);
                if w == v {
                    break;
                }
            }
            st.sccs.push(scc);
        }
    }

    let mut tarjan = Tarjan {
        flow,
        index: 0,
        indices: BTreeMap::new(),
        lowlink: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        sccs: Vec::new(),
    };
    for id in flow.steps.keys() {
        if !tarjan.indices.contains_key(id.as_str()) {
            strongconnect(id.as_str(), &mut tarjan);
        }
    }

    let mut guarded_edges = BTreeSet::new();
    for scc in tarjan.sccs {
        let is_cyclic = scc.len() > 1
            || (scc.len() == 1
                && flow
                    .steps
                    .get(scc[0])
                    .is_some_and(|st| forward_targets(st).iter().any(|(to, _)| *to == scc[0])));
        if !is_cyclic {
            continue;
        }
        let c_set: BTreeSet<&str> = scc.iter().copied().collect();
        for &node in &scc {
            if let Some(WorkflowStep::Condition {
                then,
                otherwise,
                max_reworks,
                ..
            }) = flow.steps.get(node)
                && max_reworks.or(flow.max_reworks).is_some()
            {
                let then_in = c_set.contains(then.as_str());
                let other_in = c_set.contains(otherwise.as_str());
                ensure!(
                    !(then_in && other_in),
                    "Condition {node} has no forward exit path out of cycle"
                );
                if then_in {
                    guarded_edges.insert((node.to_owned(), true));
                }
                if other_in {
                    guarded_edges.insert((node.to_owned(), false));
                }
            }
        }
        // Verify removing guarded rework edges leaves a strict DAG inside this SCC.
        fn check_dag<'a>(
            u: &'a str,
            flow: &'a WorkflowDefinition,
            c_set: &BTreeSet<&'a str>,
            guarded: &BTreeSet<(String, bool)>,
            stack: &mut BTreeSet<&'a str>,
            done: &mut BTreeSet<&'a str>,
        ) -> Result<()> {
            if done.contains(u) {
                return Ok(());
            }
            ensure!(
                stack.insert(u),
                "Automatic workflow cycle at {u} (add max_reworks on a condition step with a forward exit to bound the loop)"
            );
            if let Some(step) = flow.steps.get(u) {
                for (w, branch_kind) in forward_targets(step) {
                    if !c_set.contains(w) {
                        continue;
                    }
                    if let Some(is_then) = branch_kind
                        && guarded.contains(&(u.to_owned(), is_then))
                    {
                        continue;
                    }
                    check_dag(w, flow, c_set, guarded, stack, done)?;
                }
            }
            stack.remove(u);
            done.insert(u);
            Ok(())
        }
        let mut done = BTreeSet::new();
        for &node in &scc {
            check_dag(
                node,
                flow,
                &c_set,
                &guarded_edges,
                &mut BTreeSet::new(),
                &mut done,
            )?;
        }
    }
    Ok(guarded_edges)
}

/// Stamps `then_is_rework` / `otherwise_is_rework` on compiled `WorkflowStep::Condition` steps
/// when they cut a guarded cycle. Non-fatal if a cycle is invalid (left for `validate_definition`).
pub fn classify_guarded_rework_edges(flow: &mut WorkflowDefinition) {
    let Ok(guarded) = find_guarded_rework_edges(flow) else {
        return;
    };
    for (id, step) in &mut flow.steps {
        if let WorkflowStep::Condition {
            then_is_rework,
            otherwise_is_rework,
            ..
        } = step
        {
            *then_is_rework = guarded.contains(&(id.clone(), true));
            *otherwise_is_rework = guarded.contains(&(id.clone(), false));
        }
    }
}

/// Compiles a `WorkflowRule` into its runtime `EventSelector` for `scope_id`.
/// For `github.*` or `cardless` rules without an explicit `match.repository`, binds
/// `project_repository` (when present) so unbound repo-level GitHub events match without
/// requiring `event.project_id` to be stamped on canonical remote facts.
pub fn compile_rule_selector(
    scope_id: &str,
    rule: &WorkflowRule,
    project_repository: Option<&str>,
) -> EventSelector {
    let mut selector = rule.selector.clone();
    selector.project_id = Some(scope_id.to_owned());
    selector.types = vec![rule.event.clone()];
    if matches!(
        rule.event.as_str(),
        "card.column_entered" | "card.column_left"
    ) && selector.origin.is_none()
    {
        selector.origin = Some("local".into());
    }
    if let Some(bot) = selector.bot.as_deref() {
        let trimmed = bot.trim();
        selector.bot = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if !rule.is_bot_message_event()
        && (rule.is_github_event() || rule.cardless)
        && selector
            .repository
            .as_deref()
            .is_none_or(|r| r.trim().is_empty())
    {
        selector.repository = project_repository
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
    }
    selector
}

pub fn matches(selector: &EventSelector, event: &Event) -> bool {
    let data = &event.data;
    if selector.exclude_self && data["self_action"].as_bool() == Some(true) {
        return false;
    }
    let has_related_cards = data["related_cards"]
        .as_array()
        .is_some_and(|a| !a.is_empty());
    let repo_matches = selector.repository.as_deref().is_some_and(|v| {
        data["repository"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case(v))
    });
    let bot_matches = selector.bot.as_deref().is_none_or(|v| {
        let v_norm = if v.eq_ignore_ascii_case("chief") {
            "main"
        } else {
            v
        };
        data["bot"]
            .as_str()
            .or_else(|| data["bot_slug"].as_str())
            .or_else(|| data["bot_id"].as_str())
            .is_some_and(|b| {
                let b_norm = if b.eq_ignore_ascii_case("chief") {
                    "main"
                } else {
                    b
                };
                b_norm.eq_ignore_ascii_case(v_norm)
            })
    });
    let project_mismatch = selector.project_id.as_deref().is_some_and(|v| {
        let direct_or_related = v == event.project_id
            || data["related_cards"]
                .as_array()
                .is_some_and(|a| a.iter().any(|r| r["project_id"] == v));
        let unbound_repo_match = event.project_id.is_empty() && !has_related_cards && repo_matches;
        let unbound_bot_match = event.project_id.is_empty()
            && !has_related_cards
            && selector.bot.is_some()
            && bot_matches;
        !direct_or_related && !unbound_repo_match && !unbound_bot_match
    });
    if project_mismatch
        || !bot_matches
        || selector.actor.as_deref().is_some_and(|v| v != event.actor)
        || (selector.repository.is_some() && !repo_matches)
        || selector
            .subject
            .as_deref()
            .is_some_and(|v| data["subject"].as_str() != Some(v))
        || selector
            .origin
            .as_deref()
            .is_some_and(|v| data["origin"].as_str() != Some(v))
        || selector
            .source_kind
            .as_deref()
            .is_some_and(|v| data["source_kind"].as_str() != Some(v))
        || selector
            .reason
            .as_deref()
            .is_some_and(|v| data["reason"].as_str() != Some(v))
    {
        return false;
    }
    if let Some(card) = &selector.card_id {
        let related = data["related_cards"].as_array().is_some_and(|a| {
            a.iter().any(|r| {
                r["card_id"] == *card && (selector.include_related || r["kind"] == "source")
            })
        });
        if event.card_id != *card && !related {
            return false;
        }
    }
    if selector
        .reply_to
        .as_deref()
        .is_some_and(|v| data["reply_to"].as_str() != Some(v))
    {
        return false;
    }
    // Transition directions remain authoritative even for historical facts
    // whose snapshot metadata still contains the source column.
    let (entered, left) = match event.kind.as_str() {
        "card.stage_changed" if data["from"] != data["to"] => {
            (data["to"].as_str(), data["from"].as_str())
        }
        "card.created" | "card.restored" => (data["stage"].as_str(), None),
        "card.archived" | "card.removed" => (None, data["stage"].as_str()),
        _ => (None, None),
    };
    let column_matches = |column: Option<&str>| {
        column.is_some_and(|column| selector.column.as_deref().is_none_or(|v| column == v))
    };
    let current_column_matches = selector
        .column
        .as_deref()
        .is_none_or(|v| data["stage"].as_str().or_else(|| data["to"].as_str()) == Some(v));
    let type_match = selector.types.is_empty()
        || selector.types.iter().any(|t| {
            if t == "card.column_entered" {
                column_matches(entered)
            } else if t == "card.column_left" {
                column_matches(left)
            } else {
                current_column_matches
                    && (t == "*"
                        || t == &event.kind
                        || t.strip_suffix(".*")
                            .is_some_and(|prefix| event.kind.starts_with(&format!("{prefix}.")))
                        || (t == "card.content_changed" && event.kind == "card.updated"))
            }
        });
    type_match
        && (!selector.types.is_empty() || current_column_matches)
        && (selector.changed_fields.is_empty()
            || data["changed_fields"].as_array().is_some_and(|a| {
                selector
                    .changed_fields
                    .iter()
                    .any(|v| a.iter().any(|f| f == v))
            }))
}

#[cfg(test)]
mod column_selector_tests {
    use super::*;
    use serde_json::json;

    fn check(kind: &str, data: serde_json::Value, entered: &[&str], left: &[&str]) {
        let event = canban_timeline::event("project", "card", kind, "user", "", data);
        for (view, expected) in [("card.column_entered", entered), ("card.column_left", left)] {
            for column in ["backlog", "develop", "review"] {
                let selector =
                    serde_json::from_value(json!({"types":[view],"column":column})).unwrap();
                assert_eq!(
                    matches(&selector, &event),
                    expected.contains(&column),
                    "{kind}: {view} {column}: {}",
                    event.data
                );
            }
        }
    }

    #[test]
    fn transition_views_use_direction_even_with_stale_snapshot_metadata() {
        for stage in ["develop", "review"] {
            check(
                "card.stage_changed",
                json!({"from":"develop","to":"review","stage":stage}),
                &["review"],
                &["develop"],
            );
            check(
                "card.stage_changed",
                json!({"from":"review","to":"develop","stage":stage}),
                &["develop"],
                &["review"],
            );
        }
        check(
            "card.stage_changed",
            json!({"from":"develop","to":"develop","stage":"develop"}),
            &[],
            &[],
        );
        check("card.stage_changed", json!({"stage":"develop"}), &[], &[]);
        check("card.order_changed", json!({"stage":"develop"}), &[], &[]);
    }

    #[test]
    fn membership_views_and_mixed_type_alternatives_keep_column_constraints() {
        for kind in ["card.created", "card.restored"] {
            check(
                kind,
                json!({"stage":"backlog","from":"review","to":"develop"}),
                &["backlog"],
                &[],
            );
        }
        for kind in ["card.archived", "card.removed"] {
            check(
                kind,
                json!({"stage":"review","from":"develop","to":"backlog"}),
                &[],
                &["review"],
            );
        }
        let event = canban_timeline::event(
            "project",
            "card",
            "card.updated",
            "user",
            "",
            json!({"stage":"develop"}),
        );
        for types in [
            json!([]),
            json!(["*"]),
            json!(["card.updated", "card.column_entered"]),
            json!(["card.content_changed", "card.column_left"]),
        ] {
            for column in ["develop", "review"] {
                let selector =
                    serde_json::from_value(json!({"types":types,"column":column})).unwrap();
                assert_eq!(matches(&selector, &event), column == "develop");
            }
        }
    }

    #[test]
    fn unbound_repo_events_match_project_subscription_and_respect_exclude_self() {
        let rule = WorkflowRule {
            event: "github.issue.comment_created".into(),
            start_at: "script:filter".into(),
            cardless: true,
            selector: EventSelector {
                exclude_self: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let selector = compile_rule_selector("proj-1", &rule, Some("Org/Repo"));
        assert_eq!(selector.project_id.as_deref(), Some("proj-1"));
        assert_eq!(selector.repository.as_deref(), Some("Org/Repo"));
        assert!(selector.exclude_self);

        let external_comment = canban_timeline::event(
            "",
            "",
            "github.issue.comment_created",
            "github:alice",
            "new comment",
            json!({
                "repository": "org/repo",
                "related_cards": [],
                "self_action": false
            }),
        );
        assert!(matches(&selector, &external_comment));

        let self_comment = canban_timeline::event(
            "",
            "",
            "github.issue.comment_created",
            "github:me",
            "my comment",
            json!({
                "repository": "org/repo",
                "related_cards": [],
                "self_action": true
            }),
        );
        assert!(!matches(&selector, &self_comment));

        let other_repo = canban_timeline::event(
            "",
            "",
            "github.issue.comment_created",
            "github:alice",
            "other repo",
            json!({
                "repository": "org/other",
                "related_cards": [],
                "self_action": false
            }),
        );
        assert!(!matches(&selector, &other_repo));

        let other_project_bound = canban_timeline::event(
            "proj-2",
            "card-9",
            "github.issue.comment_created",
            "github:alice",
            "bound elsewhere",
            json!({
                "repository": "org/repo",
                "self_action": false
            }),
        );
        assert!(!matches(&selector, &other_project_bound));

        let other_project_related = canban_timeline::event(
            "",
            "",
            "github.issue.comment_created",
            "github:alice",
            "related elsewhere",
            json!({
                "repository": "org/repo",
                "related_cards": [{"project_id": "proj-2", "card_id": "card-9"}],
                "self_action": false
            }),
        );
        assert!(!matches(&selector, &other_project_related));

        // Without repository bound on the selector, unbound events do NOT match a project selector.
        let no_repo_selector = EventSelector {
            project_id: Some("proj-1".into()),
            types: vec!["github.issue.comment_created".into()],
            ..Default::default()
        };
        assert!(!matches(&no_repo_selector, &external_comment));
    }

    #[test]
    fn env_expression_validation_and_expansion_handles_vars_secrets_and_untrusted_runs() {
        let valid = BTreeMap::from([
            (
                "AUTH_HEADER".into(),
                "Bearer ${{ secrets.DEPLOY_TOKEN }}".into(),
            ),
            (
                "URL".into(),
                "https://${{ vars.API_HOST }}/v1?k=${{ secrets.API_KEY }}".into(),
            ),
        ]);
        validate_env_map(&valid, "step deploy").unwrap();
        assert!(env_value_references_secret(&valid["AUTH_HEADER"]));
        assert!(!env_value_references_secret("https://${{ vars.API_HOST }}"));

        for bad in [
            BTreeMap::from([("A".into(), "${{ secrets.UNCLOSED".into())]),
            BTreeMap::from([("A".into(), "${{ github.token }}".into())]),
            BTreeMap::from([("A".into(), "${{ secrets.BAD KEY }}".into())]),
            BTreeMap::from([("A".into(), "${{ just_name }}".into())]),
        ] {
            assert!(validate_env_map(&bad, "step bad").is_err(), "{bad:?}");
        }

        let vars = BTreeMap::from([("API_HOST".into(), "api.example.com".into())]);
        let secrets = BTreeMap::from([
            ("DEPLOY_TOKEN".into(), "tok-secret".into()),
            ("API_KEY".into(), "key-secret".into()),
        ]);

        let (trusted_val, skipped_ok) = expand_env_templates(
            "https://${{ vars.API_HOST }}/v1?k=${{ secrets.API_KEY }}",
            &vars,
            &secrets,
            true,
        );
        assert_eq!(trusted_val, "https://api.example.com/v1?k=key-secret");
        assert!(skipped_ok.is_empty());

        let (untrusted_val, skipped) = expand_env_templates(
            "https://${{ vars.API_HOST }}/v1?k=${{ secrets.API_KEY }}",
            &vars,
            &secrets,
            false,
        );
        assert_eq!(untrusted_val, "https://api.example.com/v1?k=");
        assert_eq!(skipped, vec!["API_KEY".to_owned()]);
    }
}
