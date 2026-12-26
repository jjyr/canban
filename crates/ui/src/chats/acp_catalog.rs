//! ACP runtime catalog, model/effort resolution, per-host runtime probing, and slash command caching.
//!
//! ## Owned Invariants & Boundaries
//! - **Per-host runtime authority**: `ui.chats.acp_runtimes_by_host` is keyed by canonical host ID;
//!   `ui.chats.acp_runtimes` mirrors only the recorded `catalog.owner_host` (or current operating host)
//!   so multi-host failover never leaks another host's installed runtimes or model capabilities.
//! - **Monotonic staleness fences**: per-host runtime refreshes increment `catalog.epochs[host_id]`
//!   and slash command fetches increment `BotCommandsState::generation` + match `(host_id, acp_agent, scope_key)`
//!   so out-of-order async RPC responses never overwrite newer selections.
//! - **Collapsed model/effort presentation**: model variants encoded as `<model>-<effort>` suffixes are
//!   collapsed into base models with ordered `EFFORT_TIER_ORDER` tiers while preserving full round-trip
//!   normalization for session config layers and pill labels.
use super::bot_settings::reconcile_bot_settings_for_runtimes;
use super::projection::{
    bot_for_thread, card_for_thread, is_global_project, operating_host_id, thread_scope_project_id,
};
use super::state::{offline_remote_host_error, remote_host_for_thread};
use crate::presenter::{Ui, dispatch_complete};
use canban_types::{
    Bot, BotCommandInfo, ChatThreadSummary, HandshakeFallback, ORCHESTRATOR_MODEL_ID,
    OrchestratorConfig, ResolvedSessionConfig, RuntimeConfig, SessionConfigLayer, Snapshot,
    is_orchestrator_model_id, resolve_session_agent, resolve_session_config,
};
use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Cohesive reactive and cached state for per-host ACP runtime ownership, refresh fencing,
/// and active slash-command discovery.
#[derive(Clone, Copy)]
pub(crate) struct AcpCatalogState {
    pub(crate) owner_host: Signal<Option<String>>,
    pub(crate) commands: Signal<BotCommandsState>,
    pub(crate) commands_event: Signal<(u64, Option<String>)>,
    pub(crate) epochs: Stored<BTreeMap<String, u64>>,
    pub(crate) force_loading: Stored<BTreeSet<String>>,
}

impl AcpCatalogState {
    pub(crate) fn new() -> Self {
        Self {
            owner_host: signal(None),
            commands: signal(BotCommandsState::default()),
            commands_event: signal((0, None)),
            epochs: stored(BTreeMap::new()),
            force_loading: stored(BTreeSet::new()),
        }
    }

    pub(crate) fn for_pane(self) -> Self {
        Self {
            commands: signal(BotCommandsState::default()),
            ..self
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpChoiceOption {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, alias = "supportedEfforts")]
    pub supported_efforts: Vec<String>,
    #[serde(default, alias = "defaultEffort")]
    pub default_effort: Option<String>,
    #[serde(default, alias = "effortLabels")]
    pub effort_labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpRuntimeCapabilities {
    #[serde(default)]
    pub models: Vec<AcpChoiceOption>,
    #[serde(default, alias = "currentModelId")]
    pub current_model_id: Option<String>,
    #[serde(default, alias = "currentEffort")]
    pub current_effort: Option<String>,
    #[serde(default)]
    pub modes: Vec<AcpChoiceOption>,
    #[serde(default, alias = "currentModeId")]
    pub current_mode_id: Option<String>,
    #[serde(default, alias = "supportsImage")]
    pub supports_image: bool,
    #[serde(default, alias = "supportsLoad")]
    pub supports_load: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpRuntimeEntry {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub binary: String,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub supports_orchestrator: bool,
    #[serde(default)]
    pub orchestration_caps: Option<canban_runtimes::RuntimeOrchestrationCaps>,
    #[serde(default)]
    pub capabilities: Option<AcpRuntimeCapabilities>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub default_orchestrator: Option<OrchestratorConfig>,
    #[serde(default)]
    pub probe_error: Option<String>,
}

impl AcpRuntimeEntry {
    pub fn effective_orchestration_caps(&self) -> canban_runtimes::RuntimeOrchestrationCaps {
        self.orchestration_caps
            .unwrap_or_else(|| canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id(&self.id))
    }

    /// Runtime-configured default model (`config.runtimes` / CLI adapter), falling back to
    /// handshake `capabilities.current_model_id`.
    pub fn effective_default_model(&self) -> Option<&str> {
        self.default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.capabilities
                    .as_ref()
                    .and_then(|c| c.current_model_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
    }

    /// Runtime-configured default Orchestrator config when this runtime supports orchestrator
    /// and its effective default model is an orchestrator model.
    pub fn effective_default_orchestrator(&self) -> Option<OrchestratorConfig> {
        if !self.supports_orchestrator
            || !self
                .effective_default_model()
                .is_some_and(is_any_orchestrator_model_id)
        {
            return None;
        }
        self.default_orchestrator
            .as_ref()
            .and_then(|o| o.clone().into_non_empty())
    }

    pub fn as_default_layer(&self) -> SessionConfigLayer<'_> {
        SessionConfigLayer {
            agent: Some(self.id.as_str()),
            model: self
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            effort: self
                .default_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            orchestrator: self.default_orchestrator.as_ref(),
        }
    }

    pub fn handshake_fallback(&self) -> HandshakeFallback<'_> {
        HandshakeFallback {
            current_model_id: self
                .capabilities
                .as_ref()
                .and_then(|c| c.current_model_id.as_deref()),
            current_effort: self
                .capabilities
                .as_ref()
                .and_then(|c| c.current_effort.as_deref()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcpRuntimesState {
    pub default_acp_agent: String,
    pub runtimes: Vec<AcpRuntimeEntry>,
    #[serde(skip)]
    pub loading: bool,
    pub loaded: bool,
    #[serde(skip)]
    pub error: String,
}

impl AcpRuntimesState {
    pub fn fallback_preview() -> Self {
        fn preview_choice(id: &str, name: &str, efforts: &[&str]) -> AcpChoiceOption {
            let mut effort_labels = BTreeMap::new();
            for &eff in efforts {
                let tier = match eff {
                    "low" => "Low",
                    "medium" => "Medium",
                    "high" => "High",
                    "xhigh" => "XHigh",
                    "max" => "Max",
                    other => other,
                };
                effort_labels.insert(eff.to_owned(), format!("{name} ({tier})"));
            }
            AcpChoiceOption {
                id: id.to_owned(),
                name: name.to_owned(),
                supported_efforts: efforts.iter().map(|s| (*s).to_owned()).collect(),
                default_effort: None,
                effort_labels,
            }
        }
        Self {
            default_acp_agent: "agy".to_owned(),
            runtimes: vec![
                AcpRuntimeEntry {
                    id: "agy".to_owned(),
                    name: "Antigravity (agy)".to_owned(),
                    binary: "agy".to_owned(),
                    installed: true,
                    path: Some("/usr/local/bin/agy".to_owned()),
                    is_default: true,
                    supports_orchestrator: true,
                    orchestration_caps: Some(
                        canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id("agy"),
                    ),
                    capabilities: Some(AcpRuntimeCapabilities {
                        models: vec![
                            AcpChoiceOption {
                                id: ORCHESTRATOR_MODEL_ID.to_owned(),
                                name: "Orchestrator".to_owned(),
                                supported_efforts: vec![],
                                default_effort: None,
                                effort_labels: BTreeMap::new(),
                            },
                            preview_choice(
                                "gemini-4-neon",
                                "Gemini Neon",
                                &["low", "medium", "high", "xhigh"],
                            ),
                            preview_choice(
                                "gemini-4-carbon",
                                "Gemini Carbon",
                                &["low", "medium", "high"],
                            ),
                            preview_choice(
                                "gemini-helium",
                                "Gemini Helium",
                                &["low", "medium", "high", "xhigh"],
                            ),
                            preview_choice(
                                "gemini-4-hydrogen",
                                "Gemini Hydrogen",
                                &["low", "medium", "high", "xhigh"],
                            ),
                            preview_choice(
                                "claude-opus-5-5",
                                "Claude Opus 5.5",
                                &["low", "medium", "high"],
                            ),
                            preview_choice(
                                "claude-sonnet-5-5",
                                "Claude Sonnet 5.5",
                                &["low", "medium", "high"],
                            ),
                        ],
                        current_model_id: Some("gemini-4-neon".to_owned()),
                        current_effort: Some("high".to_owned()),
                        modes: vec![
                            AcpChoiceOption {
                                id: "code".to_owned(),
                                name: "Code".to_owned(),
                                supported_efforts: vec![],
                                default_effort: None,
                                effort_labels: BTreeMap::new(),
                            },
                            AcpChoiceOption {
                                id: "plan".to_owned(),
                                name: "Plan".to_owned(),
                                supported_efforts: vec![],
                                default_effort: None,
                                effort_labels: BTreeMap::new(),
                            },
                        ],
                        current_mode_id: Some("code".to_owned()),
                        supports_image: true,
                        supports_load: true,
                    }),
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
                AcpRuntimeEntry {
                    id: "codex".to_owned(),
                    name: "Codex (codex)".to_owned(),
                    binary: "codex".to_owned(),
                    installed: true,
                    path: Some("/usr/local/bin/codex".to_owned()),
                    is_default: false,
                    supports_orchestrator: false,
                    orchestration_caps: Some(
                        canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id("codex"),
                    ),
                    capabilities: Some(AcpRuntimeCapabilities {
                        models: vec![AcpChoiceOption {
                            id: "gpt-5.4".to_owned(),
                            name: "GPT-5.4".to_owned(),
                            supported_efforts: vec![
                                "low".to_owned(),
                                "medium".to_owned(),
                                "high".to_owned(),
                                "xhigh".to_owned(),
                            ],
                            default_effort: Some("medium".to_owned()),
                            effort_labels: BTreeMap::new(),
                        }],
                        current_model_id: Some("gpt-5.4".to_owned()),
                        current_effort: Some("medium".to_owned()),
                        modes: vec![],
                        current_mode_id: None,
                        supports_image: true,
                        supports_load: true,
                    }),
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
                AcpRuntimeEntry {
                    id: "pi".to_owned(),
                    name: "Pi (pi)".to_owned(),
                    binary: "pi".to_owned(),
                    installed: false,
                    path: None,
                    is_default: false,
                    supports_orchestrator: false,
                    orchestration_caps: Some(
                        canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id("pi"),
                    ),
                    capabilities: None,
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
            ],
            loading: false,
            loaded: true,
            error: String::new(),
        }
    }

    pub fn runtime(&self, id: &str) -> Option<&AcpRuntimeEntry> {
        let needle = id.trim().to_ascii_lowercase();
        self.runtimes
            .iter()
            .find(|r| r.id.eq_ignore_ascii_case(&needle))
    }

    pub fn installed_count(&self) -> usize {
        self.runtimes.iter().filter(|r| r.installed).count()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotCommandsState {
    pub host_id: String,
    pub acp_agent: String,
    pub scope_key: String,
    pub commands: Vec<BotCommandInfo>,
    pub loading: bool,
    pub generation: u64,
}

pub fn bot_effective_acp_agent(bot: &Bot, runtimes: &AcpRuntimesState) -> String {
    let agent = bot.acp_agent.trim();
    if !agent.is_empty() {
        return agent.to_owned();
    }
    if !runtimes.default_acp_agent.trim().is_empty() {
        return runtimes.default_acp_agent.clone();
    }
    "agy".to_owned()
}

pub(crate) const AGY_PLANNER_PREFERRED_MODELS: &[&str] = &[
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-helium",
    "gemini-4-argon",
    "claude-opus-5-5",
];

pub(crate) const AGY_WORKER_PREFERRED_MODELS: &[&str] =
    &["gemini-4-hydrogen", "gemini-helium", "claude-sonnet-5-5"];

const EFFORT_TIER_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub(crate) fn is_any_orchestrator_model_id(model_id: &str) -> bool {
    let trimmed = model_id.trim();
    !trimmed.is_empty()
        && (is_orchestrator_model_id(trimmed)
            || trimmed.to_ascii_lowercase().contains("orchestrator"))
}

/// Normalizes an ACP effort tier for display/collapsing while excluding backend-rejected
/// values like `"minimal"` and preserving `"max"` for `-max`-only model labels.
pub(crate) fn normalize_effort_tier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "x-high" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

/// Canonical ACP wire/storage reasoning effort matching `canban_acp::normalize_reasoning_effort`
/// (`"low" | "medium" | "high" | "xhigh"`, mapping `"max"` -> `"xhigh"` and rejecting `"minimal"`).
pub(crate) fn canonical_acp_effort_value(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "x-high" | "max" => Some("xhigh"),
        _ => None,
    }
}

/// Whether `selected` effort matches `level` under backend `"max"` ↔ `"xhigh"` equivalence.
pub(crate) fn effort_matches_level(selected: Option<&str>, level: &str) -> bool {
    let Some(sel) = selected.and_then(canonical_acp_effort_value) else {
        return false;
    };
    canonical_acp_effort_value(level) == Some(sel)
}

fn sort_and_dedup_efforts(efforts: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(efforts.len());
    for raw in efforts {
        let Some(canon) = normalize_effort_tier(&raw) else {
            continue;
        };
        if !out.iter().any(|e| e.eq_ignore_ascii_case(canon)) {
            out.push(canon.to_owned());
        }
    }
    out.sort_by_key(|eff| {
        EFFORT_TIER_ORDER
            .iter()
            .position(|candidate| candidate.eq_ignore_ascii_case(eff))
            .unwrap_or(usize::MAX)
    });
    out
}

pub(crate) fn split_model_effort_suffix(model_id: &str) -> Option<(&str, &'static str)> {
    let trimmed = model_id.trim();
    let lower = trimmed.to_ascii_lowercase();
    for (suffix, eff) in [
        ("-xhigh", "xhigh"),
        ("/xhigh", "xhigh"),
        ("-medium", "medium"),
        ("/medium", "medium"),
        ("-high", "high"),
        ("/high", "high"),
        ("-low", "low"),
        ("/low", "low"),
        ("-max", "max"),
        ("/max", "max"),
    ] {
        if lower.ends_with(suffix) && trimmed.len() > suffix.len() {
            return Some((&trimmed[..trimmed.len() - suffix.len()], eff));
        }
    }
    None
}

fn strip_model_effort_display_suffix(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [
        "(xhigh)", "(x-high)", "(medium)", "(med)", "(high)", "(low)", "(max)", " xhigh",
        " medium", " high", " low", " max",
    ] {
        if lower.ends_with(suffix) {
            let stripped = trimmed[..trimmed.len() - suffix.len()].trim_end();
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
    }
    trimmed.to_owned()
}

pub(crate) fn collapse_acp_model_options(models: &[AcpChoiceOption]) -> Vec<AcpChoiceOption> {
    let mut effort_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut family_efforts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut family_effort_labels: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut family_default_efforts: BTreeMap<String, String> = BTreeMap::new();
    let mut unsuffixed_names: BTreeMap<String, String> = BTreeMap::new();
    let mut unsuffixed_ids: BTreeMap<String, String> = BTreeMap::new();

    for m in models {
        let id = m.id.trim();
        if id.is_empty() || is_any_orchestrator_model_id(id) {
            continue;
        }
        let def_eff = m
            .default_effort
            .as_deref()
            .and_then(normalize_effort_tier)
            .map(str::to_owned);
        if let Some((base, eff)) = split_model_effort_suffix(id) {
            let key = base.to_ascii_lowercase();
            *effort_counts.entry(key.clone()).or_insert(0) += 1;
            let effs = family_efforts.entry(key.clone()).or_default();
            effs.push(eff.to_owned());
            effs.extend(m.supported_efforts.iter().cloned());
            if let Some(de) = def_eff {
                family_default_efforts.entry(key.clone()).or_insert(de);
            }
            let labels = family_effort_labels.entry(key).or_default();
            if !m.name.trim().is_empty() {
                labels.insert(eff.to_owned(), m.name.trim().to_owned());
            }
            for (k, v) in &m.effort_labels {
                if !v.trim().is_empty() {
                    let ck = normalize_effort_tier(k)
                        .map(str::to_owned)
                        .unwrap_or_else(|| k.trim().to_ascii_lowercase());
                    labels.entry(ck).or_insert_with(|| v.trim().to_owned());
                }
            }
        } else {
            let key = id.to_ascii_lowercase();
            unsuffixed_ids
                .entry(key.clone())
                .or_insert_with(|| id.to_owned());
            if !m.name.trim().is_empty() {
                unsuffixed_names
                    .entry(key.clone())
                    .or_insert_with(|| m.name.trim().to_owned());
            }
            if let Some(de) = def_eff {
                family_default_efforts.insert(key.clone(), de);
            }
            if !m.supported_efforts.is_empty() {
                family_efforts
                    .entry(key.clone())
                    .or_default()
                    .extend(m.supported_efforts.iter().cloned());
            }
            if !m.effort_labels.is_empty() {
                let labels = family_effort_labels.entry(key).or_default();
                for (k, v) in &m.effort_labels {
                    if !v.trim().is_empty() {
                        let ck = normalize_effort_tier(k)
                            .map(str::to_owned)
                            .unwrap_or_else(|| k.trim().to_ascii_lowercase());
                        labels.entry(ck).or_insert_with(|| v.trim().to_owned());
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(models.len());
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    let mut emitted_orch = false;

    for m in models {
        let id = m.id.trim();
        if id.is_empty() {
            continue;
        }
        if is_any_orchestrator_model_id(id) {
            if !emitted_orch {
                emitted_orch = true;
                out.push(AcpChoiceOption {
                    id: ORCHESTRATOR_MODEL_ID.to_owned(),
                    name: "Orchestrator".to_owned(),
                    supported_efforts: Vec::new(),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                });
            }
            continue;
        }
        let base = split_model_effort_suffix(id).map(|(b, _)| b).unwrap_or(id);
        let base_key = base.to_ascii_lowercase();
        let eff_count = effort_counts.get(&base_key).copied().unwrap_or(0);
        let has_unsuffixed = unsuffixed_ids.contains_key(&base_key);
        let should_collapse = eff_count >= 2 || (eff_count >= 1 && has_unsuffixed);

        if should_collapse {
            if !emitted.insert(base_key.clone()) {
                continue;
            }
            let canonical_id = unsuffixed_ids
                .get(&base_key)
                .cloned()
                .unwrap_or_else(|| base.to_owned());
            let clean_name = unsuffixed_names
                .get(&base_key)
                .filter(|n| !n.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    if m.name.trim().is_empty() {
                        String::new()
                    } else {
                        strip_model_effort_display_suffix(&m.name)
                    }
                });
            let merged_efforts =
                sort_and_dedup_efforts(family_efforts.remove(&base_key).unwrap_or_default());
            let merged_labels = family_effort_labels.remove(&base_key).unwrap_or_default();
            let default_effort = family_default_efforts
                .remove(&base_key)
                .filter(|de| is_effort_supported(&merged_efforts, Some(de)));
            out.push(AcpChoiceOption {
                id: canonical_id,
                name: clean_name,
                supported_efforts: merged_efforts,
                default_effort,
                effort_labels: merged_labels,
            });
        } else {
            let id_key = id.to_ascii_lowercase();
            if !emitted.insert(id_key.clone()) {
                continue;
            }
            let merged_efforts = sort_and_dedup_efforts(
                family_efforts
                    .remove(&id_key)
                    .unwrap_or_else(|| m.supported_efforts.clone()),
            );
            let merged_labels = family_effort_labels
                .remove(&id_key)
                .unwrap_or_else(|| m.effort_labels.clone());
            let default_effort = if merged_efforts.is_empty() {
                None
            } else {
                family_default_efforts
                    .remove(&id_key)
                    .or_else(|| {
                        m.default_effort
                            .as_deref()
                            .and_then(normalize_effort_tier)
                            .map(str::to_owned)
                    })
                    .filter(|de| is_effort_supported(&merged_efforts, Some(de)))
            };
            out.push(AcpChoiceOption {
                id: id.to_owned(),
                name: m.name.trim().to_owned(),
                supported_efforts: merged_efforts,
                default_effort,
                effort_labels: merged_labels,
            });
        }
    }
    out
}

/// Unified model list for an ACP runtime: collapsed single models plus a single
/// `orchestrator` entry placed first whenever `rt.supports_orchestrator` is true
/// (matching Settings' `Default -> Orchestrator -> single models` ordering).
pub(crate) fn acp_model_options_for_runtime(rt: &AcpRuntimeEntry) -> Vec<AcpChoiceOption> {
    let raw_models = rt
        .capabilities
        .as_ref()
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    let collapsed = collapse_acp_model_options(raw_models);
    let mut single_models: Vec<AcpChoiceOption> = collapsed
        .into_iter()
        .filter(|m| !is_any_orchestrator_model_id(&m.id))
        .collect();
    if rt.supports_orchestrator {
        let mut out = Vec::with_capacity(single_models.len() + 1);
        out.push(AcpChoiceOption {
            id: ORCHESTRATOR_MODEL_ID.to_owned(),
            name: "Orchestrator".to_owned(),
            supported_efforts: Vec::new(),
            default_effort: None,
            effort_labels: BTreeMap::new(),
        });
        out.append(&mut single_models);
        out
    } else {
        single_models
    }
}

/// Candidate models for an AGY Orchestrator role (Planner or Worker):
/// puts preferred models first and appends ALL remaining non-orchestrator
/// discovered models in original order — never filtering out new models like `gemini-helium`.
pub(crate) fn acp_orchestrator_role_models(
    rt: &AcpRuntimeEntry,
    is_planner: bool,
) -> Vec<AcpChoiceOption> {
    let raw_models = rt
        .capabilities
        .as_ref()
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    let all_non_orch: Vec<AcpChoiceOption> = collapse_acp_model_options(raw_models)
        .into_iter()
        .filter(|m| !is_any_orchestrator_model_id(&m.id))
        .collect();
    let preferred = if is_planner {
        AGY_PLANNER_PREFERRED_MODELS
    } else {
        AGY_WORKER_PREFERRED_MODELS
    };
    let mut out = Vec::with_capacity(all_non_orch.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for &pref_id in preferred {
        if let Some(opt) = all_non_orch
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(pref_id))
            && seen.insert(opt.id.to_ascii_lowercase())
        {
            out.push(opt.clone());
        }
    }
    for opt in all_non_orch {
        if seen.insert(opt.id.to_ascii_lowercase()) {
            out.push(opt);
        }
    }
    out
}

pub(crate) fn default_orchestrator_role_model(is_planner: bool) -> &'static str {
    if is_planner {
        canban_runtimes::AGY_DEFAULT_PLANNER_MODEL
    } else {
        canban_runtimes::AGY_DEFAULT_WORKER_MODEL
    }
}

pub(crate) fn supported_efforts_for_orchestrator_role(
    rt: &AcpRuntimeEntry,
    is_planner: bool,
    selected_model: Option<&str>,
) -> Vec<String> {
    let active_model = selected_model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_any_orchestrator_model_id(s))
        .unwrap_or_else(|| default_orchestrator_role_model(is_planner));
    supported_efforts_for_acp_model(rt, Some(active_model))
}

pub(crate) fn default_effort_for_acp_model(rt: &AcpRuntimeEntry, model_id: &str) -> Option<String> {
    let levels = supported_efforts_for_acp_model(rt, Some(model_id));
    for preferred in ["xhigh", "high", "medium", "low", "max"] {
        if levels.iter().any(|l| l.eq_ignore_ascii_case(preferred)) {
            return Some(preferred.to_owned());
        }
    }
    levels.into_iter().next()
}

pub(crate) fn acp_model_display_name(rt: Option<&AcpRuntimeEntry>, model_id: &str) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if is_any_orchestrator_model_id(trimmed) {
        return "Orchestrator".to_owned();
    }
    if let Some(caps) = rt.and_then(|r| r.capabilities.as_ref()) {
        let collapsed = collapse_acp_model_options(&caps.models);
        let norm = normalize_selected_model_id(trimmed, &collapsed);
        if let Some(opt) = collapsed.iter().find(|m| m.id.eq_ignore_ascii_case(norm)) {
            return if opt.name.trim().is_empty() {
                opt.id.clone()
            } else {
                opt.name.clone()
            };
        }
        if let Some(opt) = caps
            .models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(trimmed))
            && !opt.name.trim().is_empty()
        {
            return opt.name.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

pub(crate) fn acp_orchestrator_pill_summary(
    orch: Option<&OrchestratorConfig>,
    rt: Option<&AcpRuntimeEntry>,
) -> String {
    fn short_model_name(id: &str, rt: Option<&AcpRuntimeEntry>) -> String {
        let trimmed = id.trim();
        let lower = trimmed.to_ascii_lowercase();
        let base_lower = split_model_effort_suffix(&lower)
            .map(|(b, _)| b)
            .unwrap_or(lower.as_str());
        match base_lower {
            "gemini-4-neon" => return "Neon".to_owned(),
            "gemini-4-carbon" => return "Carbon".to_owned(),
            "gemini-4-argon" => return "Argon".to_owned(),
            "gemini-4-hydrogen" => return "Hydrogen".to_owned(),
            "gemini-helium" => return "Helium".to_owned(),
            "gemini-3.8-flash" => return "Flash".to_owned(),
            "claude-opus-5-5" => return "Opus 5.5".to_owned(),
            "claude-sonnet-5-5" => return "Sonnet 5.5".to_owned(),
            _ => {}
        }
        let disp = acp_model_display_name(rt, trimmed);
        if let Some(rest) = disp
            .strip_prefix("Gemini ")
            .or_else(|| disp.strip_prefix("Claude "))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return rest.to_owned();
        }
        disp
    }
    fn fmt_role(
        model: Option<&str>,
        effort: Option<&str>,
        rt: Option<&AcpRuntimeEntry>,
    ) -> Option<String> {
        let eff_lbl = reasoning_effort_short_label(effort);
        match (model, eff_lbl) {
            (Some(m), Some(e)) => Some(format!("{} {e}", short_model_name(m, rt))),
            (Some(m), None) => Some(short_model_name(m, rt)),
            (None, Some(e)) => Some(format!("Default {e}")),
            (None, None) => None,
        }
    }
    let Some(n) = orch.map(OrchestratorConfig::normalized) else {
        return "Orchestrator".to_owned();
    };
    let planner = fmt_role(n.planner_model.as_deref(), n.planner_effort.as_deref(), rt);
    let worker = fmt_role(n.worker_model.as_deref(), n.worker_effort.as_deref(), rt);
    match (planner, worker) {
        (Some(p), Some(w)) => format!("Orchestrator ({p} / {w})"),
        (Some(p), None) => format!("Orchestrator ({p})"),
        (None, Some(w)) => format!("Orchestrator (Default / {w})"),
        (None, None) => "Orchestrator".to_owned(),
    }
}

pub(crate) fn extract_collapsed_model_effort<'a>(
    model_id: &'a str,
    raw_models: &[AcpChoiceOption],
) -> Option<(&'a str, &'static str)> {
    let (base, eff) = split_model_effort_suffix(model_id)?;
    let mut effort_count = 0usize;
    let mut has_unsuffixed = false;
    let mut unsuffixed_supports_efforts = false;
    for m in raw_models {
        let id = m.id.trim();
        if id.eq_ignore_ascii_case(base) {
            has_unsuffixed = true;
            if !m.supported_efforts.is_empty() {
                unsuffixed_supports_efforts = true;
            }
        } else if let Some((b, _)) = split_model_effort_suffix(id)
            && b.eq_ignore_ascii_case(base)
        {
            effort_count += 1;
        }
    }
    if effort_count >= 2 || (effort_count >= 1 && has_unsuffixed) || unsuffixed_supports_efforts {
        Some((base, eff))
    } else {
        None
    }
}

pub(crate) fn normalize_selected_model_id<'a>(
    model_id: &'a str,
    collapsed_models: &[AcpChoiceOption],
) -> &'a str {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return trimmed;
    }
    if is_any_orchestrator_model_id(trimmed) {
        return ORCHESTRATOR_MODEL_ID;
    }
    if collapsed_models
        .iter()
        .any(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return trimmed;
    }
    if let Some((base, _)) = split_model_effort_suffix(trimmed)
        && collapsed_models
            .iter()
            .any(|m| m.id.eq_ignore_ascii_case(base))
    {
        return base;
    }
    trimmed
}

pub fn reasoning_effort_short_label(effort: Option<&str>) -> Option<&'static str> {
    match effort
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("low") => Some("Low"),
        Some("medium") | Some("med") => Some("Med"),
        Some("high") => Some("High"),
        Some("xhigh") | Some("x-high") => Some("XHigh"),
        Some("max") => Some("Max"),
        Some("minimal") => Some("Minimal"),
        _ => None,
    }
}

pub(crate) fn format_effort_label(level: &str) -> String {
    if let Some(short) = reasoning_effort_short_label(Some(level)) {
        return short.to_owned();
    }
    let trimmed = level.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub fn supported_efforts_for_acp_model(
    rt: &AcpRuntimeEntry,
    selected_model: Option<&str>,
) -> Vec<String> {
    let Some(caps) = rt.capabilities.as_ref() else {
        return Vec::new();
    };
    let effective = selected_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| rt.effective_default_model());
    let Some(mid) = effective else {
        return Vec::new();
    };
    if is_any_orchestrator_model_id(mid) {
        return Vec::new();
    }
    let collapsed = collapse_acp_model_options(&caps.models);
    let normalized = normalize_selected_model_id(mid, &collapsed);
    if is_any_orchestrator_model_id(normalized) {
        return Vec::new();
    }
    let matched = collapsed
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(normalized))
        .or_else(|| caps.models.iter().find(|m| m.id.eq_ignore_ascii_case(mid)));
    let Some(opt) = matched else {
        return Vec::new();
    };
    sort_and_dedup_efforts(opt.supported_efforts.clone())
}

pub(crate) fn is_effort_supported(supported: &[String], effort: Option<&str>) -> bool {
    let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    supported
        .iter()
        .any(|level| effort_matches_level(Some(eff), level))
}

/// Resolves the concrete reasoning effort to display for `(rt, effective_model, explicit_effort)`.
///
/// Precedence:
/// 1. Explicit / inherited effort parameter
/// 2. Legacy suffixed effort extracted from `effective_model`
/// 3. Runtime-configured `rt.default_effort` (only when effective model matches `rt.default_model`,
///    or `rt.default_model` is unset and effective model matches `caps.current_model_id`)
/// 4. Runtime `caps.current_effort` (only when effective model matches `caps.current_model_id`)
/// 5. Matched model's `default_effort`
/// 6. Fallback when the effective model supports efforts: `"medium"` if supported, else first supported tier
///
/// Returns `None` for Orchestrator mode and for models that do not support reasoning effort
/// when no explicit/inferred effort is supplied.
pub fn resolve_effective_display_effort(
    rt: Option<&AcpRuntimeEntry>,
    effective_model: Option<&str>,
    explicit_effort: Option<&str>,
) -> Option<String> {
    let caps = rt.and_then(|r| r.capabilities.as_ref());
    let raw_model = effective_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| rt.and_then(AcpRuntimeEntry::effective_default_model));
    if rt.is_some_and(|r| r.supports_orchestrator)
        && raw_model.is_some_and(is_any_orchestrator_model_id)
    {
        return None;
    }

    if let Some(eff) = explicit_effort.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(eff.to_owned());
    }

    let raw_models = caps.map(|c| c.models.as_slice()).unwrap_or(&[]);
    if let Some(m) = raw_model
        && let Some((_, eff)) = extract_collapsed_model_effort(m, raw_models)
    {
        return Some(eff.to_owned());
    }

    let rt = rt?;
    let supported = supported_efforts_for_acp_model(rt, raw_model);
    if supported.is_empty() {
        return None;
    }
    let caps = rt.capabilities.as_ref()?;
    let collapsed = collapse_acp_model_options(&caps.models);
    let norm_effective = raw_model.map(|m| normalize_selected_model_id(m, &collapsed));

    // Layer 3 / 3.5: runtime-configured `default_effort` (only when model matches runtime default).
    if let (Some(eff_id), Some(rt_eff)) = (
        norm_effective,
        rt.default_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        let model_matches_rt_default = match rt
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(def_m) => {
                eff_id.eq_ignore_ascii_case(normalize_selected_model_id(def_m, &collapsed))
            }
            None => caps
                .current_model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|cur| {
                    eff_id.eq_ignore_ascii_case(normalize_selected_model_id(cur, &collapsed))
                }),
        };
        if model_matches_rt_default && is_effort_supported(&supported, Some(rt_eff)) {
            return Some(rt_eff.to_owned());
        }
    }

    if let (Some(eff_id), Some(cur_raw)) = (
        norm_effective,
        caps.current_model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        let norm_cur = normalize_selected_model_id(cur_raw, &collapsed);
        if eff_id.eq_ignore_ascii_case(norm_cur) {
            let runtime_eff = caps
                .current_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    extract_collapsed_model_effort(cur_raw, raw_models).map(|(_, eff)| eff)
                });
            if let Some(ce) = runtime_eff
                && is_effort_supported(&supported, Some(ce))
            {
                return Some(ce.to_owned());
            }
        }
    }

    if let Some(eff_id) = norm_effective {
        let matched_default = collapsed
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(eff_id))
            .and_then(|m| m.default_effort.as_deref())
            .or_else(|| {
                raw_model.and_then(|rm| {
                    caps.models
                        .iter()
                        .find(|m| m.id.eq_ignore_ascii_case(rm))
                        .and_then(|m| m.default_effort.as_deref())
                })
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(de) = matched_default
            && is_effort_supported(&supported, Some(de))
        {
            return Some(de.to_owned());
        }
    }

    if let Some(med) = supported.iter().find(|e| e.eq_ignore_ascii_case("medium")) {
        return Some(med.clone());
    }
    supported.into_iter().next()
}

/// Unified UI session configuration resolver backed by `canban_types::resolve_session_config`.
/// Used across Desktop Chats, Desktop Bot Drawer, Mobile Chats, Mobile Task Cards, and Mobile Bots.
pub fn resolve_ui_session_config_from_layers(
    thread: SessionConfigLayer<'_>,
    bot: Option<SessionConfigLayer<'_>>,
    runtimes: &AcpRuntimesState,
) -> ResolvedSessionConfig {
    let default_agent = if runtimes.default_acp_agent.trim().is_empty() {
        "agy"
    } else {
        runtimes.default_acp_agent.trim()
    };
    let (agent, _, _) = resolve_session_agent(
        thread.agent,
        bot.is_some(),
        bot.as_ref().and_then(|b| b.agent),
        default_agent,
    );
    let rt = runtimes.runtime(&agent);
    let supports_orch = rt.is_some_and(|r| r.supports_orchestrator);
    let rt_layer = rt
        .map(AcpRuntimeEntry::as_default_layer)
        .unwrap_or_default();
    let handshake = rt
        .map(AcpRuntimeEntry::handshake_fallback)
        .unwrap_or_default();
    let raw_models = rt
        .and_then(|r| r.capabilities.as_ref())
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    resolve_session_config(
        thread,
        bot,
        rt_layer,
        default_agent,
        supports_orch,
        handshake,
        |model_id| {
            extract_collapsed_model_effort(model_id, raw_models).map(|(_, eff)| eff.to_owned())
        },
    )
}

/// Resolves the canonical session configuration for any `(thread?, bot?, runtimes)` triple
/// (Conversations, Bot chats, pre-message/active Task threads).
pub fn resolve_ui_session_config(
    thread: Option<&ChatThreadSummary>,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> ResolvedSessionConfig {
    let thread_layer = thread
        .map(SessionConfigLayer::from_thread_summary)
        .unwrap_or_default();
    let bot_layer = bot.map(|b| {
        let mut layer = SessionConfigLayer::from_bot(b);
        if layer.agent.is_none() {
            let pid = b.profile_id.trim();
            if !pid.is_empty() && runtimes.runtime(pid).is_some() {
                layer.agent = Some(pid);
            }
        }
        layer
    });
    resolve_ui_session_config_from_layers(thread_layer, bot_layer, runtimes)
}

/// Formats the bottom-left session pill label directly from a [`ResolvedSessionConfig`].
pub fn format_session_pill_label(
    resolved: &ResolvedSessionConfig,
    runtimes: &AcpRuntimesState,
) -> String {
    let rt = runtimes.runtime(&resolved.agent);
    if resolved.is_orchestrator {
        return format!(
            "{} · {}",
            resolved.agent,
            acp_orchestrator_pill_summary(resolved.effective_orchestrator.as_ref(), rt)
        );
    }
    let raw_models = rt
        .and_then(|r| r.capabilities.as_ref())
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    let model_label =
        resolved.display_model.as_deref().map(|m| {
            match extract_collapsed_model_effort(m, raw_models) {
                Some((base, _)) => base.to_owned(),
                None => m.to_owned(),
            }
        });
    let resolved_effort = resolve_effective_display_effort(
        rt,
        resolved.display_model.as_deref(),
        resolved.configured_effort.as_deref(),
    );
    let mut parts = vec![resolved.agent.clone()];
    if let Some(m) = model_label {
        parts.push(m);
    }
    if let Some(eff) = reasoning_effort_short_label(resolved_effort.as_deref()) {
        parts.push(eff.to_owned());
    }
    parts.join(" · ")
}

/// Formats the `Default (...)` model row label directly from a [`ResolvedSessionConfig`].
pub fn format_session_default_model_label(
    resolved: &ResolvedSessionConfig,
    runtimes: &AcpRuntimesState,
) -> String {
    let rt = runtimes.runtime(&resolved.agent);
    if let Some(raw_model) = resolved.bot_model.as_deref() {
        let short_name = acp_model_display_name(rt, raw_model);
        return format!("Default (Bot: {short_name})");
    }
    if let Some(default_model) = rt.and_then(AcpRuntimeEntry::effective_default_model) {
        let display = acp_model_display_name(rt, default_model);
        if !display.is_empty() {
            return format!("Default ({display})");
        }
    }
    "Default".to_owned()
}

pub fn bot_acp_pill_label(bot: &Bot, runtimes: &AcpRuntimesState) -> String {
    let resolved = resolve_ui_session_config(None, Some(bot), runtimes);
    format_session_pill_label(&resolved, runtimes)
}

/// Returns `false` only when the Bot's ACP runtime explicitly reports `supports_image == false`.
pub fn bot_supports_image(runtimes: &AcpRuntimesState, bot: Option<&Bot>) -> bool {
    let Some(bot) = bot else {
        return true;
    };
    let agent = bot_effective_acp_agent(bot, runtimes);
    match runtimes
        .runtime(&agent)
        .and_then(|r| r.capabilities.as_ref())
    {
        Some(caps) => caps.supports_image,
        None => true,
    }
}

pub fn thread_effective_acp_agent(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> String {
    resolve_ui_session_config(Some(thread), bot, runtimes).agent
}

pub fn thread_effective_acp_model(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<String> {
    resolve_ui_session_config(Some(thread), bot, runtimes).explicit_or_bot_model
}

pub fn thread_effective_reasoning_effort(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<String> {
    resolve_ui_session_config(Some(thread), bot, runtimes).configured_effort
}

pub fn thread_effective_orchestrator(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<OrchestratorConfig> {
    resolve_ui_session_config(Some(thread), bot, runtimes).effective_orchestrator
}

/// Inherited Bot reasoning effort for `thread` (present only when `thread` has not overridden
/// the Bot's engine or model). Falls back to any legacy effort suffix embedded in `bot.model`
/// (e.g. `gemini-4-neon-xhigh`) so the Effort picker's `Default (...)` matches the composer pill.
pub fn thread_inherited_bot_effort(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<String> {
    resolve_ui_session_config(Some(thread), bot, runtimes).inherited_bot_effort
}

/// Label for the `Default` effort segment in the desktop composer Effort picker:
/// resolves inherited Bot effort first, otherwise falls back to the runtime/model default effort.
pub fn thread_default_effort_button_label(
    rt: Option<&AcpRuntimeEntry>,
    effective_model: Option<&str>,
    inherited_bot_effort: Option<&str>,
    supported_efforts: &[String],
) -> String {
    let norm_effective_model = effective_model.map(|m| {
        let collapsed = rt
            .and_then(|r| r.capabilities.as_ref())
            .map(|c| collapse_acp_model_options(&c.models))
            .unwrap_or_default();
        normalize_selected_model_id(m, &collapsed).to_owned()
    });
    let resolved_lbl = inherited_bot_effort
        .filter(|e| is_effort_supported(supported_efforts, Some(e)))
        .map(format_effort_label)
        .or_else(|| {
            resolve_effective_display_effort(rt, norm_effective_model.as_deref(), None)
                .filter(|e| is_effort_supported(supported_efforts, Some(e)))
                .map(|e| format_effort_label(&e))
        });
    match resolved_lbl.as_deref() {
        Some(lbl) => format!("Default ({lbl})"),
        None => "Default".to_owned(),
    }
}

/// Label for the `Default` model option in the per-thread quick model switcher:
/// returns `"Default (Bot: <model>)"` when the Bot defines an explicit default model on
/// the same engine, `"Default (<model>)"` when the active runtime exposes a default/current model,
/// otherwise `"Default"`.
pub fn thread_bot_default_model_label(
    active_agent: &str,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> String {
    let thread_layer = SessionConfigLayer {
        agent: Some(active_agent),
        ..Default::default()
    };
    let bot_layer = bot.map(SessionConfigLayer::from_bot);
    let resolved = resolve_ui_session_config_from_layers(thread_layer, bot_layer, runtimes);
    format_session_default_model_label(&resolved, runtimes)
}

pub fn format_acp_pill_label(
    agent: String,
    explicit_model: Option<String>,
    effort: Option<String>,
    orchestrator: Option<OrchestratorConfig>,
    runtimes: &AcpRuntimesState,
) -> String {
    let thread_layer = SessionConfigLayer {
        agent: Some(agent.as_str()),
        model: explicit_model.as_deref(),
        effort: effort.as_deref(),
        orchestrator: orchestrator.as_ref(),
    };
    let resolved = resolve_ui_session_config_from_layers(thread_layer, None, runtimes);
    format_session_pill_label(&resolved, runtimes)
}

pub fn effective_acp_agent_for_thread(
    snapshot: &Snapshot,
    thread_id: &str,
    runtimes: &AcpRuntimesState,
) -> String {
    let thread = snapshot.chat_threads.iter().find(|t| t.id == thread_id);
    let bot = bot_for_thread(snapshot, thread_id);
    resolve_ui_session_config(thread, bot.as_ref(), runtimes).agent
}

pub fn thread_acp_pill_label(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> String {
    let resolved = resolve_ui_session_config(Some(thread), bot, runtimes);
    format_session_pill_label(&resolved, runtimes)
}

pub fn thread_supports_image(
    runtimes: &AcpRuntimesState,
    thread: Option<&ChatThreadSummary>,
    bot: Option<&Bot>,
) -> bool {
    let Some(thread) = thread else {
        return bot_supports_image(runtimes, bot);
    };
    let agent = thread_effective_acp_agent(thread, bot, runtimes);
    match runtimes
        .runtime(&agent)
        .and_then(|r| r.capabilities.as_ref())
    {
        Some(caps) => caps.supports_image,
        None => true,
    }
}

pub fn has_available_acp_runtime(runtimes: &AcpRuntimesState, profiles: &[RuntimeConfig]) -> bool {
    if runtimes.loaded {
        runtimes.installed_count() > 0
    } else {
        profiles.iter().any(|p| p.enabled)
    }
}

pub(super) fn resolve_runtime_host_key(ui: Ui, host_id: &str) -> String {
    let trimmed = host_id.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let hosts = ui.hosts.get_untracked();
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

/// Reactively reads the cached `AcpRuntimesState` for `host_id` from `ui.chats.acp_runtimes_by_host`,
/// falling back to `ui.chats.acp_runtimes` only when `host_id` is empty or matches `acp_runtimes`'s
/// recorded owning host (or the current operating host when `acp_runtimes_owner_host` is unset).
pub fn acp_runtimes_for_host(ui: Ui, host_id: &str) -> AcpRuntimesState {
    let key = host_id.trim();
    if !key.is_empty()
        && let Some(st) = ui
            .chats
            .acp_runtimes_by_host
            .with(|map| map.get(key).cloned())
    {
        return st;
    }
    if key.is_empty() {
        return ui.chats.acp_runtimes.get();
    }
    let owner = ui.chats.catalog.owner_host.get();
    match owner.as_deref() {
        Some(owner_host) if owner_host == key => ui.chats.acp_runtimes.get(),
        Some(_) => AcpRuntimesState::default(),
        None => {
            let op_host = ui
                .hosts
                .with(|hosts| ui.snapshot.with(|snap| operating_host_id(hosts, snap)));
            if key == op_host {
                ui.chats.acp_runtimes.get()
            } else {
                AcpRuntimesState::default()
            }
        }
    }
}

/// Non-reactively reads the cached `AcpRuntimesState` for `host_id`.
pub fn acp_runtimes_for_host_untracked(ui: Ui, host_id: &str) -> AcpRuntimesState {
    let key = host_id.trim();
    if !key.is_empty()
        && let Some(st) = ui
            .chats
            .acp_runtimes_by_host
            .with_untracked(|map| map.get(key).cloned())
    {
        return st;
    }
    if key.is_empty() {
        return ui.chats.acp_runtimes.get_untracked();
    }
    let owner = ui.chats.catalog.owner_host.get_untracked();
    match owner.as_deref() {
        Some(owner_host) if owner_host == key => ui.chats.acp_runtimes.get_untracked(),
        Some(_) => AcpRuntimesState::default(),
        None => {
            let hosts = ui.hosts.get_untracked();
            let op_host = ui
                .snapshot
                .with_untracked(|snap| operating_host_id(&hosts, snap));
            if key == op_host {
                ui.chats.acp_runtimes.get_untracked()
            } else {
                AcpRuntimesState::default()
            }
        }
    }
}

pub(super) fn default_agent_from_runtimes(r: &AcpRuntimesState) -> String {
    let def = r.default_acp_agent.trim();
    if !def.is_empty() && r.runtime(def).is_none_or(|rt| rt.installed) {
        return def.to_owned();
    }
    if let Some(rt) = r.runtimes.iter().find(|rt| rt.installed) {
        return rt.id.clone();
    }
    if !def.is_empty() {
        return def.to_owned();
    }
    r.runtimes
        .first()
        .map(|rt| rt.id.clone())
        .unwrap_or_else(|| "agy".to_owned())
}

/// Ensures ACP runtimes for `host_id` have been requested if neither loaded nor already loading.
/// Uses `acp_runtimes_by_host` as the sole authority so operating-host failover never skips
/// fetching the newly active host's runtimes.
pub fn ensure_acp_runtimes_for_host(ui: Ui, host_id: &str) {
    let target_host = resolve_runtime_host_key(ui, host_id);
    let already = ui
        .chats
        .acp_runtimes_by_host
        .with_untracked(|m| m.get(&target_host).is_some_and(|s| s.loaded || s.loading));
    if !already {
        refresh_acp_runtimes_for_host(ui, &target_host);
    }
}

fn format_models_refreshed_toast(runtimes: &[AcpRuntimeEntry]) -> (String, bool) {
    let mut ok_counts = Vec::new();
    let mut failed_entries: Vec<(&str, &str)> = Vec::new();
    let mut installed_ok_count = 0usize;

    for rt in runtimes.iter().filter(|r| r.installed) {
        if let Some(err) = rt
            .probe_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            failed_entries.push((rt.id.as_str(), err));
        } else {
            installed_ok_count += 1;
            let count = rt
                .capabilities
                .as_ref()
                .map(|c| collapse_acp_model_options(&c.models).len())
                .unwrap_or(0);
            if count > 0 {
                ok_counts.push(format!("{} ({count})", rt.id));
            }
        }
    }

    if !failed_entries.is_empty() && installed_ok_count == 0 {
        let msg = if failed_entries.len() == 1 {
            let (id, err) = failed_entries[0];
            format!("Failed to refresh {id} models: {err}")
        } else {
            let failed_list: Vec<String> = failed_entries
                .iter()
                .map(|(id, _)| format!("{id} failed"))
                .collect();
            format!("Failed to refresh models · {}", failed_list.join(", "))
        };
        return (msg, true);
    }

    let mut sections = Vec::new();
    if !ok_counts.is_empty() {
        sections.push(ok_counts.join(", "));
    }
    if !failed_entries.is_empty() {
        let failed_list: Vec<String> = failed_entries
            .iter()
            .map(|(id, _)| format!("{id} failed"))
            .collect();
        sections.push(failed_list.join(", "));
    }

    if sections.is_empty() {
        ("Models refreshed".to_owned(), false)
    } else {
        (
            format!("Models refreshed · {}", sections.join(" · ")),
            false,
        )
    }
}

/// Fetches `acp.runtimes.list` for a specific `host_id`, caching into `acp_runtimes_by_host`
/// (and mirroring into `ui.chats.acp_runtimes` when `host_id` is the current operating host).
/// Guards against duplicate in-flight requests and offline hosts gracefully.
pub fn refresh_acp_runtimes_for_host(ui: Ui, host_id: &str) {
    refresh_acp_runtimes_for_host_inner(ui, host_id, false);
}

/// Forces an immediate server-side re-probe of all installed ACP runtimes on `host_id`
/// (`force_refresh: true`), bypassing cached TTLs and showing a summary toast on completion.
pub fn force_refresh_acp_runtimes_for_host(ui: Ui, host_id: &str) {
    refresh_acp_runtimes_for_host_inner(ui, host_id, true);
}

fn refresh_acp_runtimes_for_host_inner(ui: Ui, host_id: &str, force_refresh: bool) {
    let target_host = resolve_runtime_host_key(ui, host_id);
    let is_current_operating_host = |ui: Ui, host: &str| -> bool {
        let hosts = ui.hosts.get_untracked();
        let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
        host == op_host
    };
    let mirror_default = is_current_operating_host(ui, &target_host);

    if !ui.has_rpc_dispatcher() {
        let already_loaded = ui
            .chats
            .acp_runtimes_by_host
            .with_untracked(|m| m.get(&target_host).is_some_and(|s| s.loaded));
        if force_refresh || !already_loaded {
            let preview = AcpRuntimesState::fallback_preview();
            let (toast, is_err) = format_models_refreshed_toast(&preview.runtimes);
            let target_key = target_host.clone();
            ui.chats.acp_runtimes_by_host.update(|map| {
                map.insert(target_key, preview.clone());
            });
            if mirror_default {
                ui.chats.catalog.owner_host.set(Some(target_host));
                ui.chats.acp_runtimes.set(preview);
            }
            if force_refresh {
                if is_err {
                    ui.notify_error(toast);
                } else {
                    ui.notify(toast);
                }
            }
        }
        return;
    }

    if let Some(offline_err) = offline_remote_host_error(ui, &target_host) {
        let _ = ui.chats.catalog.force_loading.try_with(|set| {
            set.remove(&target_host);
        });
        let _ = ui.chats.catalog.epochs.try_with(|epochs| {
            let entry = epochs.entry(target_host.clone()).or_insert(0);
            *entry = entry.wrapping_add(1).max(1);
        });
        let key = target_host.clone();
        ui.chats.acp_runtimes_by_host.update(|map| {
            let entry = map.entry(key).or_default();
            entry.loading = false;
            entry.error = offline_err.clone();
        });
        if mirror_default {
            ui.chats.catalog.owner_host.set(Some(target_host));
            ui.chats.acp_runtimes.update(|s| {
                s.loading = false;
                s.error = offline_err.clone();
            });
        }
        if force_refresh {
            ui.notify_error(offline_err);
        }
        return;
    }

    let force_in_flight = ui
        .chats
        .catalog
        .force_loading
        .try_with(|set| set.contains(&target_host))
        .unwrap_or(false);
    if force_in_flight {
        return;
    }

    let loading = ui
        .chats
        .acp_runtimes_by_host
        .with_untracked(|m| m.get(&target_host).is_some_and(|s| s.loading));
    if loading && !force_refresh {
        return;
    }

    if force_refresh {
        let _ = ui.chats.catalog.force_loading.try_with(|set| {
            set.insert(target_host.clone());
        });
    }
    let req_epoch = ui
        .chats
        .catalog
        .epochs
        .try_with(|epochs| {
            let entry = epochs.entry(target_host.clone()).or_insert(0);
            *entry = entry.wrapping_add(1).max(1);
            *entry
        })
        .unwrap_or(1);

    let key = target_host.clone();
    ui.chats.acp_runtimes_by_host.update(|map| {
        let entry = map.entry(key).or_default();
        entry.loading = true;
        entry.error.clear();
    });
    if mirror_default {
        ui.chats.catalog.owner_host.set(Some(target_host.clone()));
        ui.chats.acp_runtimes.update(|s| {
            s.loading = true;
            s.error.clear();
        });
    }

    ui.spawn(async move {
        let params = if force_refresh {
            json!({ "host_id": target_host, "force_refresh": true })
        } else {
            json!({ "host_id": target_host })
        };
        let res = ui
            .call_routed_async("acp.runtimes.list", params, Some(&target_host))
            .await;
        let current_epoch = ui
            .chats
            .catalog
            .epochs
            .try_with(|epochs| epochs.get(&target_host).copied().unwrap_or(0))
            .unwrap_or(0);
        if current_epoch != req_epoch {
            return;
        }
        if force_refresh {
            let _ = ui.chats.catalog.force_loading.try_with(|set| {
                set.remove(&target_host);
            });
        }
        let still_operating = ui
            .hosts
            .try_get()
            .zip(ui.snapshot.try_get())
            .is_some_and(|(hosts, snap)| operating_host_id(&hosts, &snap) == target_host);
        match res {
            Ok(val) => {
                let default_acp_agent = val["default_acp_agent"]
                    .as_str()
                    .unwrap_or("agy")
                    .to_owned();
                let runtimes: Vec<AcpRuntimeEntry> =
                    serde_json::from_value(val["runtimes"].clone()).unwrap_or_default();
                let toast = force_refresh.then(|| format_models_refreshed_toast(&runtimes));
                let next_state = AcpRuntimesState {
                    default_acp_agent,
                    runtimes,
                    loading: false,
                    loaded: true,
                    error: String::new(),
                };
                if let Some(mut map) = ui.chats.acp_runtimes_by_host.try_get() {
                    map.insert(target_host.clone(), next_state.clone());
                    let _ = ui.chats.acp_runtimes_by_host.try_set(map);
                }
                if still_operating {
                    let _ = ui
                        .chats
                        .catalog
                        .owner_host
                        .try_set(Some(target_host.clone()));
                    let _ = ui.chats.acp_runtimes.try_set(next_state.clone());
                }
                if let Some(mut draft) = ui.chats.bot_editor.draft.try_get()
                    && draft.is_create_mode()
                    && draft.target_host_id == target_host
                {
                    let before = (
                        draft.acp_agent.clone(),
                        draft.model.clone(),
                        draft.reasoning_effort.clone(),
                        draft.orchestrator.clone(),
                    );
                    reconcile_bot_settings_for_runtimes(&mut draft, &next_state);
                    let after = (
                        draft.acp_agent.clone(),
                        draft.model.clone(),
                        draft.reasoning_effort.clone(),
                        draft.orchestrator.clone(),
                    );
                    if before != after {
                        let _ = ui.chats.bot_editor.draft.try_set(draft);
                    }
                }
                if let Some((msg, is_err)) = toast {
                    if is_err {
                        ui.notify_error(msg);
                    } else {
                        ui.notify(msg);
                    }
                }
            }
            Err(err) => {
                let msg = err.to_string();
                if let Some(mut map) = ui.chats.acp_runtimes_by_host.try_get() {
                    let entry = map.entry(target_host.clone()).or_default();
                    entry.loading = false;
                    entry.error = msg.clone();
                    let _ = ui.chats.acp_runtimes_by_host.try_set(map);
                }
                if still_operating && let Some(mut st) = ui.chats.acp_runtimes.try_get() {
                    st.loading = false;
                    st.error = msg.clone();
                    let _ = ui.chats.acp_runtimes.try_set(st);
                }
                if force_refresh {
                    ui.notify_error(format!("Failed to refresh models: {msg}"));
                }
            }
        }
    });
}

pub fn refresh_acp_runtimes(ui: Ui) {
    let hosts = ui.hosts.get_untracked();
    let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    refresh_acp_runtimes_for_host(ui, &op_host);
}

pub fn force_refresh_acp_runtimes(ui: Ui) {
    let hosts = ui.hosts.get_untracked();
    let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    force_refresh_acp_runtimes_for_host(ui, &op_host);
}

pub fn set_default_acp_runtime(ui: Ui, agent: String) {
    let hosts = ui.hosts.get_untracked();
    let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    set_default_acp_runtime_for_host(ui, &op_host, agent);
}

pub fn set_default_acp_runtime_for_host(ui: Ui, host_id: &str, agent: String) {
    let agent = agent.trim().to_owned();
    if agent.is_empty() {
        return;
    }
    let target_host = resolve_runtime_host_key(ui, host_id);
    if !ui.has_rpc_dispatcher() {
        let is_operating = {
            let hosts = ui.hosts.get_untracked();
            ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s)) == target_host
        };
        let target_key = target_host.clone();
        let agent_for_map = agent.clone();
        ui.chats.acp_runtimes_by_host.update(|map| {
            let st = map
                .entry(target_key)
                .or_insert_with(AcpRuntimesState::fallback_preview);
            st.default_acp_agent = agent_for_map.clone();
            for r in &mut st.runtimes {
                r.is_default = r.id == agent_for_map;
            }
        });
        if is_operating {
            ui.chats.acp_runtimes.update(|st| {
                st.default_acp_agent = agent.clone();
                for r in &mut st.runtimes {
                    r.is_default = r.id == agent;
                }
            });
        }
        ui.notify("Default agent runtime updated");
        return;
    }
    let mut params = json!({ "agent": agent });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    let refresh_host = target_host.clone();
    dispatch_complete(
        ui,
        "acp.runtimes.set_default",
        params,
        move |res| match res {
            Ok(_) => {
                ui.notify("Default agent runtime updated");
                refresh_acp_runtimes_for_host(ui, &refresh_host);
            }
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        },
    );
}

/// Fetch slash commands & skills for the active ACP runtime + workspace scope via
/// `acp.commands.list`, fenced by `(generation, host_id, acp_agent, scope_key)` so
/// stale async responses never overwrite a newly selected project, thread, host, or runtime.
pub fn load_acp_commands(
    ui: Ui,
    host_id: String,
    acp_agent: String,
    scope_key: String,
    thread_id: String,
    project_id: Option<String>,
) {
    if acp_agent.trim().is_empty() {
        ui.chats.catalog.commands.update(|s| {
            s.generation = s.generation.wrapping_add(1);
            s.host_id.clear();
            s.acp_agent.clear();
            s.scope_key.clear();
            s.commands.clear();
            s.loading = false;
        });
        return;
    }
    if !ui.has_rpc_dispatcher() {
        return;
    }
    let next_gen = ui
        .chats
        .catalog
        .commands
        .with_untracked(|s| s.generation.wrapping_add(1));
    let switching = ui.chats.catalog.commands.with_untracked(|s| {
        s.host_id != host_id || s.acp_agent != acp_agent || s.scope_key != scope_key
    });
    ui.chats.catalog.commands.update(|s| {
        s.host_id = host_id.clone();
        s.acp_agent = acp_agent.clone();
        s.scope_key = scope_key.clone();
        s.loading = true;
        s.generation = next_gen;
        if switching {
            s.commands.clear();
        }
    });
    let expected_host = host_id.clone();
    let expected_agent = acp_agent.clone();
    let expected_scope = scope_key.clone();
    let mut params = json!({ "acp_agent": acp_agent });
    if !thread_id.is_empty() {
        params["thread_id"] = json!(thread_id);
    }
    if let Some(pid) = project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_global_project(s))
    {
        params["project_id"] = json!(pid);
    }
    if let Some(remote_host) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(remote_host);
    }
    ui.spawn(async move {
        let res = ui.call_pane_rpc("acp.commands.list", params).await;
        let Some(mut current) = ui.chats.catalog.commands.try_get() else {
            return;
        };
        if current.generation != next_gen
            || current.host_id != expected_host
            || current.acp_agent != expected_agent
            || current.scope_key != expected_scope
        {
            return;
        }
        current.loading = false;
        if let Ok(val) = res {
            current.commands = super::commands::parse_bot_commands_response(&val);
        }
        let _ = ui.chats.catalog.commands.try_set(current);
    });
}

/// Stable workspace scope key for slash command & project skill caching.
///
/// Distinguishes card worktrees, project-scoped conversations, and global/bot threads
/// so switching projects or worktrees refreshes project skills without flashing when
/// moving between conversations inside the same project.
pub fn commands_scope_key_for_thread(snapshot: &Snapshot, thread_id: &str) -> String {
    if let Some(card) = card_for_thread(snapshot, thread_id) {
        if let Some(path) = card
            .workspace
            .as_ref()
            .map(|w| w.path.trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                card.worktree
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        {
            return format!("worktree:{path}");
        }
        if !card.project_id.trim().is_empty() && !is_global_project(&card.project_id) {
            return format!("project:{}", card.project_id);
        }
    }
    if let Some(pid) = thread_scope_project_id(snapshot, thread_id) {
        return format!("project:{pid}");
    }
    String::new()
}
