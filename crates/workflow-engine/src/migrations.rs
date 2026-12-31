//! Linear workflow YAML schema migrations, analogous to `canban_storage::migrations`.
//!
//! Runtime code (`source`, `stages`, `definition`, and Studio UI) targets only [`CURRENT`].
//! Historical workflow defaults or structural rewrites live exclusively in sequential
//! [`Migration`] steps here so core authoring/runtime modules never accumulate legacy branches.
use crate::source::Document;
use anyhow::{Result, ensure};

pub const BASELINE: u32 = 1;
pub const CURRENT: u32 = 16;

pub struct Migration {
    pub version: u32,
    pub up: fn(&mut Document) -> Result<()>,
}

const STEPS: &[Migration] = &[
    Migration {
        version: 2,
        up: v2_omit_builtin_default_prompts,
    },
    Migration {
        version: 3,
        up: v3_decision_aware_default_prompts,
    },
    Migration {
        version: 4,
        up: v4_deliver_merger_role,
    },
    Migration {
        version: 5,
        up: v5_deliver_merge_strategy,
    },
    Migration {
        version: 6,
        up: v6_script_and_env,
    },
    Migration {
        version: 7,
        up: v7_deliver_batch_and_test,
    },
    Migration {
        version: 8,
        up: v8_schedules,
    },
    Migration {
        version: 9,
        up: v9_global_scope,
    },
    Migration {
        version: 10,
        up: v10_diff_review_prompt,
    },
    Migration {
        version: 11,
        up: v11_cardless_and_event_selectors,
    },
    Migration {
        version: 12,
        up: v12_env_secret_expressions,
    },
    Migration {
        version: 13,
        up: v13_agent_default_and_override,
    },
    Migration {
        version: 14,
        up: v14_bot_steps_and_triggers,
    },
    Migration {
        version: 15,
        up: v15_agent_bot_and_runtime,
    },
    Migration {
        version: 16,
        up: v16_parallel_and_max_reworks,
    },
];

/// Migrate a parsed [`Document`] from any supported [`BASELINE`]..=[`CURRENT`] version to [`CURRENT`].
/// Returns `Ok(true)` if `doc` was upgraded from an older schema version.
pub fn upgrade(doc: &mut Document) -> Result<bool> {
    ensure!(
        CURRENT == STEPS.last().map_or(BASELINE, |s| s.version),
        "Workflow migration registry and CURRENT schema disagree"
    );
    for (i, step) in STEPS.iter().enumerate() {
        ensure!(
            step.version == BASELINE + i as u32 + 1,
            "Workflow migration versions must be consecutive"
        );
    }
    if !(BASELINE..=CURRENT).contains(&doc.schema) {
        canban_types::dst_mark!("workflow.migration_invalid_schema_rejected");
        anyhow::bail!(
            "Unsupported workflow schema {}; supported {BASELINE}..={CURRENT}",
            doc.schema
        );
    }
    if doc.schema == CURRENT {
        canban_types::dst_mark!("workflow.migration_already_current");
        return Ok(false);
    }
    let before = doc.schema;
    for step in STEPS
        .iter()
        .filter(|s| s.version > before && s.version <= CURRENT)
    {
        (step.up)(doc)?;
        doc.schema = step.version;
        canban_types::dst_mark!("workflow.migration_step_applied");
    }
    canban_types::dst_assert_eq!(
        doc.schema,
        CURRENT,
        "workflow migration invariant violated: upgraded schema does not match CURRENT"
    );
    Ok(true)
}

/// Upgrade raw YAML text to [`CURRENT`] while preserving leading `#` header comment lines
/// when structural re-encoding is needed. Returns `Ok(Some(upgraded_yaml))` when `raw` was
/// on an older schema version, or `Ok(None)` when already at [`CURRENT`].
pub fn upgrade_yaml(raw: &str) -> Result<Option<String>> {
    ensure!(
        raw.len() <= 2 * 1024 * 1024,
        "Workflow source exceeds 2 MiB"
    );
    let mut doc = crate::source::parse_raw(raw)?;
    if !upgrade(&mut doc)? {
        return Ok(None);
    }
    let leading_comments: Vec<&str> = raw
        .lines()
        .take_while(|l| {
            let t = l.trim();
            t.is_empty() || t.starts_with('#')
        })
        .collect();
    let encoded = crate::source::encode(&doc)?;
    if leading_comments.iter().any(|l| l.trim().starts_with('#')) {
        Ok(Some(format!("{}\n{encoded}", leading_comments.join("\n"))))
    } else {
        Ok(Some(encoded))
    }
}

/// Schema 2: Built-in default step prompts are resolved at compile time instead of being
/// materialized verbatim in YAML. Strip unmodified v1 built-in prompts so future default
/// prompt refinements take effect automatically while preserving user-customized prompts.
fn v2_omit_builtin_default_prompts(doc: &mut Document) -> Result<()> {
    const V1_BUILTINS: &[&str] = &[
        "Analyze the Card task, inspect relevant repository files, and write a concise implementation plan with files to change, risks, and validation steps in your report. Do not modify code in this planning step.",
        "Implement the card task in the supplied working directory. Explain your changes and validation in your report.",
        "Implement the card task in the supplied working directory, commit your changes on the Card branch, and explain your changes and validation in your report.",
        "Review the work for this card. Inspect the code and earlier results, then write an ordinary Markdown review report. Report findings and any remaining concerns. Do not implement unrelated changes.",
        "Perform pre-merge verification for this card. Run tests and checks in the working directory, verify there are no blockers or unintended changes, and summarize readiness in your report.",
    ];
    for step in &mut doc.steps {
        if step.uses != "agent" {
            continue;
        }
        let strip = step
            .with
            .get("instruction")
            .and_then(|v| v.as_str())
            .is_some_and(|instr| {
                let trimmed = instr.trim();
                trimmed.is_empty() || V1_BUILTINS.contains(&trimmed)
            });
        if strip {
            step.with.remove("instruction");
        }
    }
    Ok(())
}

/// Schema 3: Default step prompts become decision-aware (allowing `--state backlog` when a Card
/// is already implemented or obsolete). Advancing the schema triggers recompilation of active
/// `WorkflowRevision`s on startup and strips any materialized v2 default prompt strings.
fn v3_decision_aware_default_prompts(doc: &mut Document) -> Result<()> {
    v2_omit_builtin_default_prompts(doc)
}

/// Schema 4: `deliver` steps gain dedicated `@merger` conflict resolution (`with.profile`,
/// defaulting to `@merger` at runtime while keeping `on_changes_requested` for human rework).
/// Strips explicit `profile: merger` on `deliver` steps so the built-in default stays clean.
fn v4_deliver_merger_role(doc: &mut Document) -> Result<()> {
    for step in &mut doc.steps {
        if step.uses == "deliver"
            && step
                .with
                .get("profile")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p.trim().is_empty() || p.trim() == "merger")
        {
            step.with.remove("profile");
        }
    }
    Ok(())
}

/// Schema 5: `deliver` steps gain configurable `with.strategy` (`rebase` default, `squash`,
/// or `merge`). Strips explicit `strategy: rebase` (or blank strings) so the built-in default
/// remains clean in YAML.
fn v5_deliver_merge_strategy(doc: &mut Document) -> Result<()> {
    for step in &mut doc.steps {
        if step.uses == "deliver"
            && step
                .with
                .get("strategy")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.trim().is_empty() || s.trim() == "rebase")
        {
            step.with.remove("strategy");
        }
    }
    Ok(())
}

/// Normalize script steps and strip empty `env` maps / redundant script defaults for schema v6.
fn v6_script_and_env(doc: &mut Document) -> Result<()> {
    doc.env.retain(|k, _| !k.trim().is_empty());
    for step in &mut doc.steps {
        step.env.retain(|k, _| !k.trim().is_empty());
        if let Some(shell) = &step.shell
            && shell.trim().is_empty()
        {
            step.shell = None;
        }
        if let Some(wd) = &step.working_directory
            && wd.trim().is_empty()
        {
            step.working_directory = None;
        }
        if step.continue_on_error == Some(false) {
            step.continue_on_error = None;
        }
        if step.uses.trim() == "script"
            && step.run.is_none()
            && let Some(run) = step
                .with
                .remove("run")
                .and_then(|v| v.as_str().map(str::to_string))
        {
            step.run = Some(run);
        }
        if (step.uses.trim().is_empty() && step.run.is_some()) || step.uses.trim() == "script" {
            step.uses = "script".into();
        }
    }
    Ok(())
}

/// Schema 7: `deliver` steps gain `with.batch_size` (default `5`) and optional `with.test_command`.
/// Strips redundant default `batch_size: 5` and blank `test_command` strings so YAML stays concise.
fn v7_deliver_batch_and_test(doc: &mut Document) -> Result<()> {
    for step in &mut doc.steps {
        if step.uses == "deliver" {
            if step
                .with
                .get("batch_size")
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n == u64::from(canban_types::DEFAULT_MERGE_BATCH_SIZE))
            {
                step.with.remove("batch_size");
            }
            if step
                .with
                .get("test_command")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.trim().is_empty())
            {
                step.with.remove("test_command");
            }
        }
    }
    Ok(())
}

/// Schema 8: Scheduled workflow rules (`on.<rule>.cron` and GitHub Actions `on.schedule` array
/// shorthand). Normalizes blank `timezone` / `card` fields and fills missing `start_at` on
/// schedule rules from the first step in `steps`.
fn v8_schedules(doc: &mut Document) -> Result<()> {
    let first_step = doc.steps.first().map(|s| s.id.clone());
    for rule in doc.on.values_mut() {
        if rule.cron.is_some() && rule.event.trim().is_empty() {
            rule.event = "schedule".into();
        }
        if let Some(cron) = &mut rule.cron {
            *cron = cron.trim().to_owned();
        }
        if rule
            .timezone
            .as_deref()
            .is_some_and(|tz| tz.trim().is_empty() || tz.trim().eq_ignore_ascii_case("local"))
        {
            rule.timezone = None;
        }
        if let Some(card) = &mut rule.card {
            if card.column.as_deref().is_some_and(|c| c.trim().is_empty()) {
                card.column = None;
            }
            if card.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
                card.title = None;
            }
            if card.body.as_deref().is_some_and(|b| b.trim().is_empty()) {
                card.body = None;
            }
        }
        if rule.is_schedule()
            && rule.start_at.trim().is_empty()
            && let Some(first) = &first_step
        {
            rule.start_at = first.clone();
        }
    }
    Ok(())
}

/// Schema 9: Host-level Global workflow scope (`scope: global`). Global workflows omit Board
/// columns and card-creating schedule rules; Project workflows omit `scope:` in canonical YAML.
fn v9_global_scope(doc: &mut Document) -> Result<()> {
    if doc.scope == canban_types::WorkflowScope::Global {
        doc.columns.clear();
    }
    Ok(())
}

/// Schema 10: Default review prompt guides `@reviewer` to stage local unpublished diff review
/// drafts via `canban review draft`. Strip any verbatim v8 default review instruction so the
/// updated built-in prompt takes effect automatically while preserving customized instructions.
fn v10_diff_review_prompt(doc: &mut Document) -> Result<()> {
    const V8_REVIEW_BUILTIN: &str = "Review the Card diff and earlier results without unrelated edits. Verify correctness, edge cases, and validation coverage, then report findings and remaining concerns with `--state completed` (or `--state blocked` if critical issues require human attention).";
    for step in &mut doc.steps {
        if step.uses != "agent" {
            continue;
        }
        if step
            .with
            .get("instruction")
            .and_then(|v| v.as_str())
            .is_some_and(|instr| instr.trim() == V8_REVIEW_BUILTIN)
        {
            step.with.remove("instruction");
        }
    }
    Ok(())
}

/// Schema 11: Cardless event-driven workflow rules (`on.<rule>.cardless`) and self-action
/// filtering (`match.exclude_self`). Normalizes whitespace in `match.repository` and drops
/// blank repository selectors so canonical YAML stays clean.
fn v11_cardless_and_event_selectors(doc: &mut Document) -> Result<()> {
    for rule in doc.on.values_mut() {
        if let Some(repo) = rule.selector.repository.as_deref() {
            let trimmed = repo.trim();
            if trimmed.is_empty() {
                rule.selector.repository = None;
            } else if trimmed != repo {
                rule.selector.repository = Some(trimmed.to_owned());
            }
        }
    }
    Ok(())
}

/// Schema 12: Workflow and step `env` values support `${{ secrets.KEY }}` and `${{ vars.KEY }}`
/// expressions resolved against Project, Agent, and Global scopes at execution time.
fn v12_env_secret_expressions(_doc: &mut Document) -> Result<()> {
    Ok(())
}

/// Schema 13: replace `with.profile` on `uses: agent` steps with mutually exclusive
/// `default_agent` (allows `Card.assignee` override) and `override` (enforces fixed role).
fn v13_agent_default_and_override(doc: &mut Document) -> Result<()> {
    for step in &mut doc.steps {
        if step.kind() != "agent" {
            continue;
        }
        let Some(raw) = step.with.remove("profile") else {
            continue;
        };
        let Some(prof) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let is_review_role = step.stage.as_deref() == Some("review")
            || step.id.contains("review")
            || prof == "reviewer";
        if is_review_role {
            step.with
                .entry("override".to_owned())
                .or_insert_with(|| serde_json::json!(prof));
        } else {
            step.with
                .entry("default_agent".to_owned())
                .or_insert_with(|| serde_json::json!(prof));
        }
    }
    Ok(())
}

/// Schema 14: Bot-native workflow steps (`uses: bot.post`, `uses: bot.ask`), `event: bot.message`
/// triggers with `match.bot`, and optional `bot` delivery targets on scheduled rules.
/// Normalizes whitespace on bot slugs and drops blank optional string fields.
fn v14_bot_steps_and_triggers(doc: &mut Document) -> Result<()> {
    for rule in doc.on.values_mut() {
        if let Some(bot) = rule.selector.bot.as_deref() {
            let trimmed = bot.trim();
            if trimmed.is_empty() {
                rule.selector.bot = None;
            } else if trimmed != bot {
                rule.selector.bot = Some(trimmed.to_owned());
            }
        }
        if let Some(bot) = rule.bot.as_deref() {
            let trimmed = bot.trim();
            if trimmed.is_empty() {
                rule.bot = None;
            } else if trimmed != bot {
                rule.bot = Some(trimmed.to_owned());
            }
        }
    }
    for step in &mut doc.steps {
        if matches!(step.kind(), "bot.post" | "bot.ask") {
            if let Some(raw) = step.with.get("bot").and_then(|v| v.as_str()) {
                let trimmed = raw.trim();
                if trimmed != raw {
                    step.with
                        .insert("bot".to_owned(), serde_json::json!(trimmed));
                }
            }
            for optional_key in ["title", "on_timeout", "default_choice"] {
                if step
                    .with
                    .get(optional_key)
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.trim().is_empty())
                {
                    step.with.remove(optional_key);
                }
            }
            if let Some(on_timeout) = &step.on_timeout
                && on_timeout.trim().is_empty()
            {
                step.on_timeout = None;
            }
        }
    }
    Ok(())
}

fn is_known_runtime_id(raw: &str) -> bool {
    let id = raw.trim();
    if id.is_empty() {
        return false;
    }
    matches!(id, "codex" | "claude" | "agy" | "pi")
        || id.starts_with("herdr-")
        || canban_runtimes::builtin_catalog()
            .iter()
            .any(|entry| entry.id == id)
}

fn classify_legacy_target(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() || canban_types::is_legacy_role_id(trimmed) {
        (None, None)
    } else if is_known_runtime_id(trimmed) {
        (None, Some(trimmed.to_owned()))
    } else {
        (Some(trimmed.to_owned()), None)
    }
}

fn take_trimmed_string(
    map: &mut std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
) -> Option<String> {
    map.remove(key).and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

fn normalize_optional_target_key(
    map: &mut std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
) -> Option<String> {
    let val = map.get(key)?;
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim().to_owned();
            if trimmed.is_empty() {
                map.remove(key);
                None
            } else {
                if trimmed != *s {
                    map.insert(key.to_owned(), serde_json::json!(trimmed));
                }
                Some(trimmed)
            }
        }
        serde_json::Value::Null => {
            map.remove(key);
            None
        }
        _ => None,
    }
}

/// Schema 15: Remove legacy `profile`, `default_agent`, and `override` keys from `agent` and
/// `deliver` steps in favor of explicit `with.bot` and `with.runtime`. Built-in legacy roles
/// (`developer`, `reviewer`, `planner`, `merger`) are dropped (default runtime); known runtime
/// IDs map to `with.runtime`; all other custom IDs map to `with.bot`.
fn v15_agent_bot_and_runtime(doc: &mut Document) -> Result<()> {
    for step in &mut doc.steps {
        match step.kind() {
            "agent" => {
                let legacy_override = take_trimmed_string(&mut step.with, "override");
                let legacy_default = take_trimmed_string(&mut step.with, "default_agent");
                let legacy_profile = take_trimmed_string(&mut step.with, "profile");
                let explicit_bot = normalize_optional_target_key(&mut step.with, "bot");
                let explicit_runtime = normalize_optional_target_key(&mut step.with, "runtime");
                if explicit_bot.is_none()
                    && explicit_runtime.is_none()
                    && let Some(raw) = legacy_override.or(legacy_default).or(legacy_profile)
                {
                    let (bot, runtime) = classify_legacy_target(&raw);
                    if let Some(b) = bot {
                        step.with.insert("bot".to_owned(), serde_json::json!(b));
                    } else if let Some(rt) = runtime {
                        step.with
                            .insert("runtime".to_owned(), serde_json::json!(rt));
                    }
                }
            }
            "deliver" => {
                let legacy_profile = take_trimmed_string(&mut step.with, "profile");
                let explicit_bot = normalize_optional_target_key(&mut step.with, "bot");
                let explicit_runtime = normalize_optional_target_key(&mut step.with, "runtime");
                if explicit_bot.is_none()
                    && explicit_runtime.is_none()
                    && let Some(raw) = legacy_profile
                {
                    let (bot, runtime) = classify_legacy_target(&raw);
                    if let Some(b) = bot {
                        step.with.insert("bot".to_owned(), serde_json::json!(b));
                    } else if let Some(rt) = runtime {
                        step.with
                            .insert("runtime".to_owned(), serde_json::json!(rt));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Schema 16: Adds `max_reworks` loop guardrails and `uses: parallel` read-only fan-out.
/// Strips redundant defaults on `parallel` and `script` steps while keeping all `schema: 1..=15`
/// workflows 100% behaviorally identical.
fn v16_parallel_and_max_reworks(doc: &mut Document) -> Result<()> {
    for step in &mut doc.steps {
        let kind = step.kind().to_owned();
        if kind == "parallel" {
            if step
                .with
                .get("mode")
                .and_then(|v| v.as_str())
                .is_some_and(|m| m.trim().is_empty() || m.trim() == "read_only")
            {
                step.with.remove("mode");
            }
            if step
                .with
                .get("failure_policy")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p.trim().is_empty() || p.trim() == "allow_partial")
            {
                step.with.remove("failure_policy");
            }
            if step.with.get("publish_draft").and_then(|v| v.as_bool()) == Some(true) {
                step.with.remove("publish_draft");
            }
            if step.with.get("timeout_seconds").and_then(|v| v.as_u64())
                == Some(canban_types::DEFAULT_PARALLEL_TIMEOUT_SECONDS)
            {
                step.with.remove("timeout_seconds");
            }
        }
        if kind == "script" && doc.max_reworks.is_none() && step.max_reworks == Some(1) {
            step.max_reworks = None;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_v1_builtin_prompts_and_preserves_custom_prompts_and_header_comments() {
        let v1 = r#"# Team workflow header
schema: 1
id: delivery:demo
name: Development
on:
  develop:
    event: card.column_entered
    start_at: agent:develop
    match:
      column: develop
steps:
  - id: agent:develop
    uses: agent
    with:
      profile: developer
      instruction: Implement the card task in the supplied working directory. Explain your changes and validation in your report.
    next: agent:custom
  - id: agent:custom
    uses: agent
    with:
      profile: reviewer
      instruction: Check security invariants specifically.
    next: __end
  - id: __end
    uses: complete
"#;
        let upgraded = upgrade_yaml(v1).unwrap().expect("v1 should upgrade to v2");
        assert!(upgraded.starts_with("# Team workflow header\n"));
        let doc = crate::source::parse(&upgraded).unwrap();
        assert_eq!(doc.schema, CURRENT);
        assert!(
            !doc.steps[0].with.contains_key("instruction"),
            "unmodified v1 default prompt is stripped"
        );
        assert!(
            !doc.steps[0].with.contains_key("profile")
                && !doc.steps[0].with.contains_key("default_agent")
                && !doc.steps[0].with.contains_key("override")
                && !doc.steps[0].with.contains_key("bot")
                && !doc.steps[0].with.contains_key("runtime"),
            "legacy developer role is dropped on v15 upgrade"
        );
        assert_eq!(
            doc.steps[1].with["instruction"].as_str(),
            Some("Check security invariants specifically."),
            "custom prompt is preserved verbatim"
        );
        assert!(
            !doc.steps[1].with.contains_key("override")
                && !doc.steps[1].with.contains_key("bot")
                && !doc.steps[1].with.contains_key("runtime"),
            "legacy reviewer role is dropped on v15 upgrade"
        );
        assert!(
            upgrade_yaml(&upgraded).unwrap().is_none(),
            "already-current YAML is untouched"
        );
    }

    #[test]
    fn v5_strips_redundant_default_rebase_strategy_and_keeps_squash_or_merge() {
        let v4 = r#"schema: 4
id: delivery:demo
name: Development
on:
  review:
    event: card.column_entered
    start_at: deliver:review
    match:
      column: review
steps:
  - id: deliver:review
    uses: deliver
    with:
      strategy: rebase
      sync_upstream: true
    next: deliver:squash
  - id: deliver:squash
    uses: deliver
    with:
      strategy: squash
    next: __end
  - id: __end
    uses: complete
"#;
        let upgraded = upgrade_yaml(v4).unwrap().expect("v4 should upgrade to v5");
        let doc = crate::source::parse(&upgraded).unwrap();
        assert_eq!(doc.schema, CURRENT);
        assert!(
            !doc.steps[0].with.contains_key("strategy"),
            "default rebase strategy is stripped"
        );
        assert_eq!(
            doc.steps[1].with.get("strategy").and_then(|v| v.as_str()),
            Some("squash"),
            "non-default strategy is preserved"
        );
    }

    #[test]
    fn v6_normalizes_script_steps_and_strips_redundant_defaults() {
        let v5 = r#"schema: 5
id: delivery:demo
name: Development
on:
  develop:
    event: card.column_entered
    start_at: test
    match:
      column: develop
steps:
  - id: test
    uses: script
    with:
      run: cargo test
    continue_on_error: false
    next: __end
  - id: __end
    uses: complete
"#;
        let upgraded = upgrade_yaml(v5).unwrap().expect("v5 should upgrade to v6");
        let doc = crate::source::parse(&upgraded).unwrap();
        assert_eq!(doc.schema, CURRENT);
        assert_eq!(doc.steps[0].uses, "script");
        assert_eq!(doc.steps[0].run.as_deref(), Some("cargo test"));
        assert!(!doc.steps[0].with.contains_key("run"));
        assert!(doc.steps[0].continue_on_error.is_none());
        assert!(upgrade_yaml(&upgraded).unwrap().is_none());
    }

    #[test]
    fn v7_strips_redundant_deliver_batch_defaults_and_preserves_custom() {
        let v6 = r#"schema: 6
id: delivery:demo
name: Development
on:
  review:
    event: card.column_entered
    start_at: deliver:review
    match:
      column: review
steps:
  - id: deliver:review
    uses: deliver
    with:
      batch_size: 5
      test_command: "   "
    next: deliver:custom
  - id: deliver:custom
    uses: deliver
    with:
      batch_size: 10
      test_command: cargo test
    next: __end
  - id: __end
    uses: complete
"#;
        let upgraded = upgrade_yaml(v6).unwrap().expect("v6 should upgrade to v7");
        let doc = crate::source::parse(&upgraded).unwrap();
        assert_eq!(doc.schema, CURRENT);
        assert!(!doc.steps[0].with.contains_key("batch_size"));
        assert!(!doc.steps[0].with.contains_key("test_command"));
        assert_eq!(doc.steps[1].with["batch_size"], serde_json::json!(10));
        assert_eq!(
            doc.steps[1].with["test_command"].as_str(),
            Some("cargo test")
        );
        assert!(upgrade_yaml(&upgraded).unwrap().is_none());
    }

    #[test]
    fn v10_strips_legacy_review_builtin_and_preserves_custom_review_prompt() {
        let v8 = r#"schema: 8
id: delivery:demo
name: Development
on:
  review:
    event: card.column_entered
    start_at: agent:review
    match:
      column: review
steps:
  - id: agent:review
    uses: agent
    with:
      profile: reviewer
      instruction: Review the Card diff and earlier results without unrelated edits. Verify correctness, edge cases, and validation coverage, then report findings and remaining concerns with `--state completed` (or `--state blocked` if critical issues require human attention).
    next: agent:custom
  - id: agent:custom
    uses: agent
    with:
      profile: reviewer
      instruction: Focus only on SQL migrations.
    next: __end
  - id: __end
    uses: complete
"#;
        let v9 = v8.replacen("schema: 8", "schema: 9", 1);
        for source in [v8, &v9] {
            let upgraded = upgrade_yaml(source)
                .unwrap()
                .expect("legacy YAML should upgrade");
            let doc = crate::source::parse(&upgraded).unwrap();
            assert_eq!(doc.schema, CURRENT);
            assert!(!doc.steps[0].with.contains_key("instruction"));
            assert_eq!(
                doc.steps[1]
                    .with
                    .get("instruction")
                    .and_then(|v| v.as_str()),
                Some("Focus only on SQL migrations.")
            );
            assert!(upgrade_yaml(&upgraded).unwrap().is_none());
        }
    }

    #[test]
    fn v11_normalizes_repository_selectors_and_preserves_cardless_and_exclude_self() {
        let v10 = r#"schema: 10
id: github:triage
name: Issue Triage
on:
  comment:
    event: github.issue.comment_created
    start_at: filter
    cardless: true
    match:
      repository: "  org/repo  "
      exclude_self: true
  blank_repo:
    event: github.issue.opened
    start_at: filter
    match:
      repository: "   "
steps:
  - id: filter
    run: echo ok
"#;
        let upgraded = upgrade_yaml(v10)
            .unwrap()
            .expect("v10 should upgrade to v11");
        let doc = crate::source::parse(&upgraded).unwrap();
        assert_eq!(doc.schema, CURRENT);
        assert!(doc.on["comment"].cardless);
        assert!(doc.on["comment"].selector.exclude_self);
        assert_eq!(
            doc.on["comment"].selector.repository.as_deref(),
            Some("org/repo")
        );
        assert_eq!(doc.on["blank_repo"].selector.repository, None);
        assert!(upgrade_yaml(&upgraded).unwrap().is_none());
    }

    #[test]
    fn v12_upgrades_v11_preserving_env_secret_expressions() {
        let v11 = r#"schema: 11
id: delivery:demo
name: Development
on:
  develop:
    event: card.column_entered
    start_at: script:check
    match:
      column: develop
env:
  CI: "true"
steps:
  - id: script:check
    run: ./check.sh
    env:
      DEPLOY_TOKEN: ${{ secrets.STAGING_TOKEN }}
    next: __end
  - id: __end
    uses: complete
"#;
        let upgraded = upgrade_yaml(v11)
            .unwrap()
            .expect("v11 should upgrade to v12");
        let doc = crate::source::parse(&upgraded).unwrap();
        assert_eq!(doc.schema, CURRENT);
        assert_eq!(
            doc.steps[0].env.get("DEPLOY_TOKEN").map(String::as_str),
            Some("${{ secrets.STAGING_TOKEN }}")
        );
        assert!(upgrade_yaml(&upgraded).unwrap().is_none());

        // Verify v14 -> v15 maps legacy roles -> unset, known runtimes -> runtime, custom IDs -> bot.
        let v14 = r#"schema: 14
id: migration:v15
name: Migration V15
on:
  develop:
    event: card.column_entered
    start_at: a_role
steps:
  - id: a_role
    uses: agent
    with:
      default_agent: developer
    next: a_rt
  - id: a_rt
    uses: agent
    with:
      override: codex
    next: a_herdr
  - id: a_herdr
    uses: agent
    with:
      default_agent: herdr-custom
    next: a_bot
  - id: a_bot
    uses: agent
    with:
      default_agent: ops-bot
    next: d_legacy
  - id: d_legacy
    uses: deliver
    with:
      profile: merger
    next: d_rt
  - id: d_rt
    uses: deliver
    with:
      profile: agy
    next: d_bot
  - id: d_bot
    uses: deliver
    with:
      profile: release-bot
    next: __end
  - id: __end
    uses: complete
"#;
        let upgraded_v14 = upgrade_yaml(v14)
            .unwrap()
            .expect("v14 should upgrade to v15");
        let d15 = crate::source::parse(&upgraded_v14).unwrap();
        assert_eq!(d15.schema, CURRENT);
        assert!(d15.steps[0].with.is_empty());
        assert_eq!(
            d15.steps[1].with.get("runtime"),
            Some(&serde_json::json!("codex"))
        );
        assert!(!d15.steps[1].with.contains_key("override"));
        assert_eq!(
            d15.steps[2].with.get("runtime"),
            Some(&serde_json::json!("herdr-custom"))
        );
        assert_eq!(
            d15.steps[3].with.get("bot"),
            Some(&serde_json::json!("ops-bot"))
        );
        assert!(!d15.steps[4].with.contains_key("profile"));
        assert!(!d15.steps[4].with.contains_key("bot"));
        assert!(!d15.steps[4].with.contains_key("runtime"));
        assert_eq!(
            d15.steps[5].with.get("runtime"),
            Some(&serde_json::json!("agy"))
        );
        assert_eq!(
            d15.steps[6].with.get("bot"),
            Some(&serde_json::json!("release-bot"))
        );
        assert!(upgrade_yaml(&upgraded_v14).unwrap().is_none());
    }
}
