pub mod timers;
use anyhow::Result;
use canban_types::{AgentRun, Config, ExecutionTrigger, Lifecycle, Project, RuntimeConfig, now};
/// Resolve an explicit runtime ID, otherwise the global default.
pub fn select(config: &Config, explicit: Option<&str>) -> Result<RuntimeConfig> {
    select_in_project(config, None, explicit)
}
/// Resolve a runtime ID in an optional Project context (checking `enabled` and `agent_overrides`).
pub fn select_in_project(
    config: &Config,
    project: Option<&Project>,
    explicit: Option<&str>,
) -> Result<RuntimeConfig> {
    let profile = if let Some(id) = explicit {
        let p = config
            .runtimes
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| anyhow::anyhow!("Unknown runtime '{id}'"))?;
        if !p.enabled {
            anyhow::bail!("Runtime '{id}' is disabled; enable it in Settings before dispatching");
        }
        p
    } else {
        let acp = config
            .default_acp_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let def = {
            let trimmed = config.default_agent.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        };
        let pick = acp
            .and_then(|id| {
                config
                    .runtimes
                    .iter()
                    .find(|p| p.id == id && p.enabled && !p.is_identity())
            })
            .or_else(|| {
                def.and_then(|id| {
                    config
                        .runtimes
                        .iter()
                        .find(|p| p.id == id && p.enabled && !p.is_identity())
                })
            })
            .or_else(|| {
                config
                    .runtimes
                    .iter()
                    .find(|p| p.enabled && !p.is_identity())
            });
        match pick {
            Some(p) => p,
            None => {
                let fallback_id = acp.or(def).unwrap_or("");
                if let Some(disabled) = config
                    .runtimes
                    .iter()
                    .find(|p| p.id == fallback_id && !p.enabled)
                {
                    anyhow::bail!(
                        "Runtime '{}' is disabled; enable it in Settings before dispatching",
                        disabled.id
                    );
                }
                anyhow::bail!("Unknown runtime '{fallback_id}'");
            }
        }
    };
    Ok(canban_runtimes::apply_project_override(
        config, project, profile,
    ))
}
/// Mentions select their runtime; automatic stages use their reference or default.
pub fn select_for_stage(
    config: &Config,
    stage_profile: Option<&str>,
    explicit: Option<&str>,
) -> Result<RuntimeConfig> {
    select_for_stage_in_project(config, None, stage_profile, explicit)
}
pub fn select_for_stage_in_project(
    config: &Config,
    project: Option<&Project>,
    stage_profile: Option<&str>,
    explicit: Option<&str>,
) -> Result<RuntimeConfig> {
    select_in_project(config, project, explicit.or(stage_profile))
}
/// Specification for queuing a new [`AgentRun`] on a card.
///
/// Centralizes initial queued-run defaults (`number = 1`, `state = "queued"`, empty runtime
/// connection state) so dispatchers and fixtures build [`AgentRun`] values without long
/// positional argument lists or post-construction field patching.
#[derive(Clone, Debug)]
pub struct AgentRunSpec<'a> {
    pub project: &'a str,
    pub card: &'a str,
    pub number: u32,
    pub stage: &'a str,
    pub trigger: ExecutionTrigger,
    pub profile: RuntimeConfig,
    pub instruction: String,
    pub on_completed: Option<String>,
    pub card_number: u64,
    pub require_human_review: bool,
}

impl<'a> AgentRunSpec<'a> {
    pub fn new(
        project: &'a str,
        card: &'a str,
        stage: &'a str,
        trigger: impl Into<ExecutionTrigger>,
        profile: RuntimeConfig,
        instruction: impl Into<String>,
    ) -> Self {
        Self {
            project,
            card,
            number: 1,
            stage,
            trigger: trigger.into(),
            profile,
            instruction: instruction.into(),
            on_completed: None,
            card_number: 0,
            require_human_review: false,
        }
    }

    pub fn number(mut self, number: u32) -> Self {
        self.number = number;
        self
    }

    pub fn on_completed(mut self, on_completed: Option<String>) -> Self {
        self.on_completed = on_completed;
        self
    }

    pub fn card_number(mut self, card_number: u64) -> Self {
        self.card_number = card_number;
        self
    }

    pub fn require_human_review(mut self, require_human_review: bool) -> Self {
        self.require_human_review = require_human_review;
        self
    }

    /// Materializes a queued [`AgentRun`] stamped with `canban_types::now()`.
    pub fn build(self) -> AgentRun {
        self.build_at(now())
    }

    /// Pure clock-injected variant of [`Self::build`].
    pub fn build_at(self, now_ms: u64) -> AgentRun {
        AgentRun {
            workflow_run_id: None,
            workflow_step: None,
            resume_session: false,
            trigger: self.trigger,
            stage: self.stage.into(),
            profile: self.profile,
            instruction: self.instruction,
            on_completed: self.on_completed,
            require_human_review: self.require_human_review,
            workspace: None,
            directory: None,
            lifecycle: Lifecycle::default(),
            project_id: self.project.into(),
            card_id: self.card.into(),
            card_number: self.card_number,
            number: self.number,
            state: "queued".into(),
            core_id: None,
            terminal: None,
            cwd: String::new(),
            input_path: String::new(),
            output_path: None,
            observed: None,
            error: None,
            started_at: None,
            updated_at: now_ms,
            provider_session_id: None,
            close_state: String::new(),
            turn_ended_at: None,
            response_path: None,
            completed_at: None,
            completion_turn: None,
            close_requested_at: None,
            connection_state: String::new(),
            pending: None,
            applied_env: Default::default(),
            applied_env_fingerprint: String::new(),
        }
    }
}

/// This is an automatic admission budget, not a cap on retained terminals.
/// Verified waits and idle states release slots; unknown launches reserve them.
pub fn active_count(snapshot: &canban_types::Snapshot) -> usize {
    active_count_at(snapshot, canban_types::now())
}

/// Pure clock-injected variant of [`active_count`].
pub fn active_count_at(snapshot: &canban_types::Snapshot, _at: u64) -> usize {
    let active_acp = snapshot
        .acp_sessions
        .iter()
        .filter(|s| s.state.is_active())
        .count();
    active_acp
        + snapshot
            .configuration_sessions
            .iter()
            .filter(|s| {
                matches!(
                    s.state.as_str(),
                    "starting" | "unknown" | "running" | "working"
                ) && !snapshot.terminals.iter().any(|t| {
                    t.id == s.id
                        && t.runtime
                            .as_ref()
                            .is_some_and(|r| r.state == "finished" || r.connection == "replaced")
                })
            })
            .count()
        + snapshot
            .merge_batches
            .iter()
            .filter(|b| {
                matches!(
                    b.state.as_str(),
                    "starting" | "unknown" | "running" | "working"
                ) && !b.thread_id.as_deref().is_some_and(|tid| {
                    snapshot
                        .acp_sessions
                        .iter()
                        .any(|s| s.thread_id == tid && s.state.is_active())
                }) && !(b.thread_id.is_none()
                    && snapshot.terminals.iter().any(|t| {
                        t.id == b.id
                            && t.runtime.as_ref().is_some_and(|r| {
                                r.state == "finished" || r.connection == "replaced"
                            })
                    }))
            })
            .count()
        + snapshot
            .scheduled_runs
            .iter()
            .filter(|r| {
                !r.creates_card
                    && r.terminal_id.is_some()
                    && matches!(
                        r.state.as_str(),
                        "starting" | "unknown" | "running" | "working"
                    )
            })
            .count()
}

/// Workflow runs to release from `admit` gates, in admission order.
pub fn admissions(snapshot: &canban_types::Snapshot, max_agents: usize) -> Vec<String> {
    admissions_at(snapshot, max_agents, canban_types::now())
}

/// Pure clock-injected variant of [`admissions`].
pub fn admissions_at(
    snapshot: &canban_types::Snapshot,
    max_agents: usize,
    now_ms: u64,
) -> Vec<String> {
    use canban_types::WorkflowStep;
    let card = |id: &str| snapshot.cards.iter().find(|c| c.id == id);
    let queued = snapshot
        .merge_batches
        .iter()
        .filter(|b| b.state == "queued")
        .count()
        + snapshot
            .scheduled_runs
            .iter()
            .filter(|r| !r.creates_card && r.state == "queued")
            .count();
    let mut free = max_agents.saturating_sub(active_count_at(snapshot, now_ms) + queued);
    // (project, workflow, gate step, column) -> admitted Cards still in that column.
    let mut ready = std::collections::BTreeMap::<(String, String, String, String), u32>::new();
    for run in snapshot.workflow_runs.iter().filter(|r| r.active()) {
        let gate = &run.inputs["ready_gate"];
        let (Some(step), Some(column)) = (gate["step"].as_str(), gate["column"].as_str()) else {
            continue;
        };
        if run
            .card_id
            .as_deref()
            .and_then(card)
            .is_some_and(|c| c.active() && c.stage == column)
        {
            *ready
                .entry((
                    run.project_id.clone(),
                    run.workflow_id.clone(),
                    step.into(),
                    column.into(),
                ))
                .or_default() += 1;
        }
    }
    let mut waiting: Vec<_> = snapshot
        .workflow_runs
        .iter()
        .filter(|r| r.active() && r.state == "waiting_capacity")
        .filter_map(|run| {
            let c = run.card_id.as_deref().and_then(card)?;
            if !c.active() || c.resolved() || c.human_gate.is_some() || c.attention.is_some() {
                return None;
            }
            let Some(WorkflowStep::Admit {
                agent_slot,
                max_ready,
                ..
            }) = run.step.as_ref().and_then(|k| run.definition.steps.get(k))
            else {
                return None;
            };
            let mut peers: Vec<_> = snapshot
                .cards
                .iter()
                .filter(|p| p.active() && p.project_id == c.project_id && p.stage == c.stage)
                .collect();
            peers.sort_by(|a, b| a.board_cmp(b));
            let position = peers
                .iter()
                .position(|p| p.id == c.id)
                .unwrap_or(usize::MAX);
            Some((position, run.created_at, run, c, *agent_slot, *max_ready))
        })
        .collect();
    waiting.sort_by(|a, b| (a.0, a.1, &a.2.id).cmp(&(b.0, b.1, &b.2.id)));
    let mut admitted = Vec::new();
    for (_, _, run, c, agent_slot, max_ready) in waiting {
        if agent_slot && free == 0 {
            continue;
        }
        let key = (
            run.project_id.clone(),
            run.workflow_id.clone(),
            run.step.clone().unwrap_or_default(),
            c.stage.clone(),
        );
        if let Some(limit) = max_ready
            && ready.get(&key).copied().unwrap_or(0) >= limit
        {
            continue;
        }
        if agent_slot {
            free -= 1;
        }
        if max_ready.is_some() {
            *ready.entry(key).or_default() += 1;
        }
        admitted.push(run.id.clone());
    }
    admitted
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profile_selection_uses_explicit_then_stage_then_global_default() {
        let mut config = Config::default();
        assert_eq!(
            select_for_stage(&config, Some("codex"), Some("claude"))
                .unwrap()
                .id,
            "claude"
        );
        assert_eq!(
            select_for_stage(&config, Some("claude"), None).unwrap().id,
            "claude"
        );
        // Empty default_agent + unset default_acp_agent falls back to first enabled non-identity runtime.
        assert_eq!(select_for_stage(&config, None, None).unwrap().id, "codex");
        config.default_acp_agent = Some("claude".into());
        assert_eq!(select_for_stage(&config, None, None).unwrap().id, "claude");
        let missing_err = select_for_stage(&config, Some("missing"), None)
            .unwrap_err()
            .to_string();
        assert_eq!(missing_err, "Unknown runtime 'missing'");
        assert!(select_for_stage(&config, Some("codex"), Some("missing")).is_err());

        let mut disabled = config.clone();
        disabled
            .runtimes
            .iter_mut()
            .find(|p| p.id == "claude")
            .unwrap()
            .enabled = false;
        let disabled_err = select_for_stage(&disabled, None, Some("claude"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            disabled_err,
            "Runtime 'claude' is disabled; enable it in Settings before dispatching"
        );
        // Default resolution skips disabled default_acp_agent and picks first enabled runtime.
        assert_eq!(select_for_stage(&disabled, None, None).unwrap().id, "codex");

        config.runtimes.push(RuntimeConfig {
            id: "custom-dev".into(),
            identity: true,
            preset: Some("codex".into()),
            role_instruction: "Dev".into(),
            ..Default::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let resolved = canban_runtimes::resolve(config, dir.path()).unwrap();
        let mut proj = Project {
            github: None,
            detected_github: None,
            github_disconnected: false,
            delivery_mode: Default::default(),
            agent_overrides: std::collections::BTreeMap::from([(
                "custom-dev".into(),
                canban_types::ProjectAgentOverride {
                    agent: Some("agy".into()),
                    model: Some("gemini-4-carbon-low".into()),
                    effort: Some("low".into()),
                    orchestrator: None,
                },
            )]),
            tags: Default::default(),
            id: "p".into(),
            name: "P".into(),
            directory: "/tmp".into(),
            workflow: Default::default(),
            target_branch: None,
            autopilot_card_cap: None,
            created_at: 0,
        };
        let selected = select_in_project(&resolved, Some(&proj), Some("custom-dev")).unwrap();
        assert_eq!(selected.id, "custom-dev");
        assert_eq!(selected.command()[0], "agy");
        assert_eq!(selected.model.as_deref(), Some("gemini-4-carbon-low"));
        assert_eq!(selected.effort.as_deref(), Some("low"));
        proj.agent_overrides.clear();
        let fallback = select_in_project(&resolved, Some(&proj), Some("custom-dev")).unwrap();
        assert_eq!(fallback.command()[0], "codex");
    }
}
