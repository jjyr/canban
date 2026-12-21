use crate::{
    Bot, ChatThread, ChatThreadSummary, DEFAULT_ACP_AGENT, OrchestratorConfig,
    is_orchestrator_model_id, legacy_agy_orchestrator_preset,
};

fn trim_non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Overrides supplied by a single session inheritance layer (Thread, Bot, or Runtime Default).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionConfigLayer<'a> {
    pub agent: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub orchestrator: Option<&'a OrchestratorConfig>,
}

impl<'a> SessionConfigLayer<'a> {
    pub fn from_thread(thread: &'a ChatThread) -> Self {
        Self {
            agent: trim_non_empty(thread.acp_agent.as_deref()),
            model: trim_non_empty(thread.acp_model.as_deref()),
            effort: trim_non_empty(thread.reasoning_effort.as_deref()),
            orchestrator: thread.orchestrator.as_ref(),
        }
    }

    pub fn from_thread_summary(thread: &'a ChatThreadSummary) -> Self {
        Self {
            agent: trim_non_empty(thread.acp_agent.as_deref()),
            model: trim_non_empty(thread.acp_model.as_deref()),
            effort: trim_non_empty(thread.reasoning_effort.as_deref()),
            orchestrator: thread.orchestrator.as_ref(),
        }
    }

    pub fn from_bot(bot: &'a Bot) -> Self {
        Self {
            agent: trim_non_empty(Some(bot.acp_agent.as_str())),
            model: trim_non_empty(bot.model.as_deref()),
            effort: trim_non_empty(bot.reasoning_effort.as_deref()),
            orchestrator: bot.orchestrator.as_ref(),
        }
    }
}

/// Optional handshake-reported default (Layer 4, display-only; never forces wire overrides).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HandshakeFallback<'a> {
    pub current_model_id: Option<&'a str>,
    pub current_effort: Option<&'a str>,
}

/// Canonical resolved session configuration shared by backend turn execution,
/// warm-session matching, Desktop UI, and Mobile UI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedSessionConfig {
    /// Resolved runtime/agent ID (`"agy"`, `"codex"`, `"pi"`, etc.).
    pub agent: String,
    /// Bot's effective agent ID when a Bot is present.
    pub bot_agent: Option<String>,
    /// True when the thread explicitly selected an agent different from the Bot's effective agent.
    pub thread_overrides_bot_agent: bool,
    /// True when the thread explicitly selected a model different from the Bot's explicit model.
    pub thread_overrides_bot_model: bool,

    /// Explicit thread-level overrides (trimmed non-empty).
    pub thread_model: Option<String>,
    pub thread_effort: Option<String>,
    pub thread_orchestrator: Option<OrchestratorConfig>,

    /// Inherited Bot-level values (only populated when `!thread_overrides_bot_agent`).
    pub bot_model: Option<String>,
    pub inherited_bot_effort: Option<String>,
    pub inherited_bot_orchestrator: Option<OrchestratorConfig>,

    /// Runtime-level defaults (from `config.runtimes[agent]` or host CLI fallback adapter).
    pub runtime_default_model: Option<String>,
    pub runtime_default_effort: Option<String>,
    pub runtime_default_orchestrator: Option<OrchestratorConfig>,

    /// Effective model from Thread -> Bot (Layers 1 -> 2), without runtime/handshake fallback.
    pub explicit_or_bot_model: Option<String>,
    /// Wire-authoritative configured model from Layers 1 -> 2 -> 3/3.5.
    /// `None` means no layer pinned a model, so backend keeps its native session default.
    pub configured_model: Option<String>,
    /// Display model from Layers 1 -> 2 -> 3/3.5 -> Layer 4 handshake fallback.
    pub display_model: Option<String>,
    /// True when `supports_orchestrator` is true and `display_model` is an orchestrator model.
    pub is_orchestrator: bool,

    /// Wire-authoritative configured reasoning effort from Layers 1 -> 2 -> 3/3.5.
    /// Always `None` when `is_orchestrator` is true; never leaks across model changes.
    pub configured_effort: Option<String>,

    /// Merged orchestrator config (`thread` over `bot` over `runtime_default`, including legacy
    /// preset expansion). Always `None` when `!is_orchestrator`.
    pub effective_orchestrator: Option<OrchestratorConfig>,
}

/// Resolves `(effective_agent, bot_effective_agent, thread_overrides_bot_agent)` before looking up
/// per-runtime defaults and capabilities.
pub fn resolve_session_agent(
    thread_agent: Option<&str>,
    bot_present: bool,
    bot_agent: Option<&str>,
    default_agent: &str,
) -> (String, Option<String>, bool) {
    let fallback = trim_non_empty(Some(default_agent)).unwrap_or(DEFAULT_ACP_AGENT);
    let eff_bot_agent = bot_present.then(|| trim_non_empty(bot_agent).unwrap_or(fallback));
    let th_agent = trim_non_empty(thread_agent);
    let effective_agent = th_agent.or(eff_bot_agent).unwrap_or(fallback).to_owned();
    let thread_overrides_bot_agent = match (th_agent, eff_bot_agent) {
        (Some(ta), Some(ba)) => !ta.eq_ignore_ascii_case(ba),
        _ => false,
    };
    (
        effective_agent,
        eff_bot_agent.map(str::to_owned),
        thread_overrides_bot_agent,
    )
}

/// Resolves the canonical session configuration across all 4 layers:
/// 1. Thread (`thread`)
/// 2. Bot (`bot`, when thread did not override the Bot's agent)
/// 3. Runtime Default (`runtime_default`: `config.runtimes[agent]` or host CLI fallback adapter)
/// 4. Handshake Fallback (`handshake`, display-only)
pub fn resolve_session_config<F>(
    thread: SessionConfigLayer<'_>,
    bot: Option<SessionConfigLayer<'_>>,
    runtime_default: SessionConfigLayer<'_>,
    default_agent: &str,
    supports_orchestrator: bool,
    handshake: HandshakeFallback<'_>,
    infer_model_effort: F,
) -> ResolvedSessionConfig
where
    F: Fn(&str) -> Option<String>,
{
    let (agent, bot_agent, thread_overrides_bot_agent) = resolve_session_agent(
        thread.agent,
        bot.is_some(),
        bot.as_ref().and_then(|b| b.agent),
        default_agent,
    );

    let thread_model = trim_non_empty(thread.model).map(str::to_owned);
    let bot_model = if !thread_overrides_bot_agent {
        bot.as_ref()
            .and_then(|b| trim_non_empty(b.model))
            .map(str::to_owned)
    } else {
        None
    };
    let runtime_default_model = trim_non_empty(runtime_default.model).map(str::to_owned);

    let explicit_or_bot_model = thread_model.clone().or_else(|| bot_model.clone());
    let configured_model = explicit_or_bot_model
        .clone()
        .or_else(|| runtime_default_model.clone());
    let display_model = configured_model
        .clone()
        .or_else(|| trim_non_empty(handshake.current_model_id).map(str::to_owned));

    let is_orchestrator = supports_orchestrator
        && display_model
            .as_deref()
            .is_some_and(is_orchestrator_model_id);

    let thread_overrides_bot_model = thread_model.as_deref().is_some_and(|tm| {
        !bot_model
            .as_deref()
            .is_some_and(|bm| bm.eq_ignore_ascii_case(tm))
    });
    let bot_overrides_runtime_model = bot_model.as_deref().is_some_and(|bm| {
        !runtime_default_model
            .as_deref()
            .is_some_and(|rm| rm.eq_ignore_ascii_case(bm))
    });
    let thread_overrides_runtime_model = thread_model.as_deref().is_some_and(|tm| {
        !runtime_default_model
            .as_deref()
            .is_some_and(|rm| rm.eq_ignore_ascii_case(tm))
    });

    let inherit_bot_model_settings = !thread_overrides_bot_agent && !thread_overrides_bot_model;
    let inherit_runtime_model_settings =
        !thread_overrides_runtime_model && (thread_model.is_some() || !bot_overrides_runtime_model);

    let thread_effort = trim_non_empty(thread.effort).map(str::to_owned);
    let inherited_bot_effort = if inherit_bot_model_settings {
        bot.as_ref()
            .and_then(|b| trim_non_empty(b.effort))
            .map(str::to_owned)
            .or_else(|| bot_model.as_deref().and_then(&infer_model_effort))
    } else {
        None
    };
    let runtime_default_effort = if supports_orchestrator
        && runtime_default_model
            .as_deref()
            .is_some_and(is_orchestrator_model_id)
    {
        None
    } else {
        trim_non_empty(runtime_default.effort)
            .map(str::to_owned)
            .or_else(|| {
                runtime_default_model
                    .as_deref()
                    .and_then(&infer_model_effort)
            })
    };

    let configured_effort = if is_orchestrator {
        None
    } else {
        thread_effort
            .clone()
            .or_else(|| inherited_bot_effort.clone())
            .or_else(|| {
                if inherit_runtime_model_settings {
                    runtime_default_effort.clone()
                } else {
                    None
                }
            })
    };

    let thread_orchestrator = thread
        .orchestrator
        .cloned()
        .and_then(OrchestratorConfig::into_non_empty);
    let non_orch_thread_model_override = thread_model
        .as_deref()
        .is_some_and(|m| !is_orchestrator_model_id(m));

    let inherited_bot_orchestrator =
        if !thread_overrides_bot_agent && !non_orch_thread_model_override {
            bot.as_ref().and_then(|b| {
                b.orchestrator
                    .cloned()
                    .and_then(OrchestratorConfig::into_non_empty)
                    .or_else(|| {
                        if supports_orchestrator {
                            trim_non_empty(b.model).and_then(legacy_agy_orchestrator_preset)
                        } else {
                            None
                        }
                    })
            })
        } else {
            None
        };

    let runtime_default_orchestrator = if supports_orchestrator
        && runtime_default_model
            .as_deref()
            .is_some_and(is_orchestrator_model_id)
    {
        runtime_default
            .orchestrator
            .cloned()
            .and_then(OrchestratorConfig::into_non_empty)
            .or_else(|| {
                runtime_default_model
                    .as_deref()
                    .and_then(legacy_agy_orchestrator_preset)
            })
    } else {
        None
    };

    let effective_orchestrator = if is_orchestrator {
        let mut base = OrchestratorConfig::default();
        if let Some(ref rt_orch) = runtime_default_orchestrator {
            base = rt_orch.merge_fallback(&base);
        }
        if let Some(ref bot_orch) = inherited_bot_orchestrator {
            base = bot_orch.merge_fallback(&base);
        }
        if let Some(ref th_orch) = thread_orchestrator {
            base = th_orch.merge_fallback(&base);
        } else if let Some(preset) = thread_model
            .as_deref()
            .and_then(legacy_agy_orchestrator_preset)
        {
            base = preset.merge_fallback(&base);
        }
        base.into_non_empty()
    } else {
        None
    };

    ResolvedSessionConfig {
        agent,
        bot_agent,
        thread_overrides_bot_agent,
        thread_overrides_bot_model,
        thread_model,
        thread_effort,
        thread_orchestrator,
        bot_model,
        inherited_bot_effort,
        inherited_bot_orchestrator,
        runtime_default_model,
        runtime_default_effort,
        runtime_default_orchestrator,
        explicit_or_bot_model,
        configured_model,
        display_model,
        is_orchestrator,
        configured_effort,
        effective_orchestrator,
    }
}
