//! Built-in Herdr interactive CLI Agent catalog.
//!
//! Covers all 24 official interactive CLI agents recognized by Herdr's terminal
//! detector and resume planner (`codex`, `claude`, `agy`, `gemini`, `opencode`,
//! `cursor`, `pi`, `omp`, `copilot`, `droid`, `amp`, `kimi`, `kiro`, `qwen`,
//! `devin`, `cline`, `grok`, `hermes`, `kilo`, `qodercli`, `letta`, `mastracode`,
//! `maki`, `muse`), plus helper construction for dynamic Herdr templates.

use crate::{acp::AcpBackendKind, orchestration::RuntimeOrchestrationCaps};
use canban_types::{ExitAction, ORCHESTRATOR_MODEL_ID, RuntimeConfig, is_orchestrator_model_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const AGY_ORCHESTRATOR_CLI_MODEL: &str = "gemini-pro-orchestrator-neon";
pub const AGY_DEFAULT_PLANNER_MODEL: &str = "gemini-4-neon";
pub const AGY_DEFAULT_WORKER_MODEL: &str = "gemini-4-hydrogen";
const AGY_PLANNER_MODEL_IDS: &[&str] = &[
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-helium",
    "gemini-4-argon",
    "claude-opus-5-5",
];
const AGY_WORKER_MODEL_IDS: &[&str] = &["gemini-4-hydrogen", "gemini-helium", "claude-sonnet-5-5"];

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    /// Optional per-model effort capability override:
    /// - `None`: fall back to the parent `CatalogEntry.supported_efforts`.
    /// - `Some([])`: this model explicitly does not support reasoning effort flags.
    /// - `Some(levels)`: exact effort levels supported by this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_efforts: Option<Vec<String>>,
    /// Optional default reasoning effort for this model when no explicit effort is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Exact display labels per effort level (e.g. `"xhigh" -> "Gemini Neon (XHigh)"`),
    /// required by `agy --settings '{"orchestrator":{"planner":...,"executor":...}}'`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_labels: BTreeMap<String, String>,
}

const AGY_EFFORT_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub fn known_agy_models(fallback: &[ModelOption]) -> Vec<ModelOption> {
    fallback.to_vec()
}

/// Merge dynamically probed `agy` models ahead of built-in fallback models so live labels
/// (including newly released models such as `gemini-helium`) always take precedence while
/// preserving fallback entries for unprobed models and backfilling missing `supported_efforts`
/// and `effort_labels`.
pub fn merge_agy_models(probed: &[ModelOption], fallback: &[ModelOption]) -> Vec<ModelOption> {
    let mut merged = collapse_agy_models(probed.to_vec());
    let collapsed_fallback = collapse_agy_models(fallback.to_vec());
    for fb in collapsed_fallback {
        if let Some(existing) = merged.iter_mut().find(|m| m.id == fb.id) {
            if existing
                .supported_efforts
                .as_ref()
                .is_none_or(Vec::is_empty)
                && let Some(levels) = fb.supported_efforts.filter(|l| !l.is_empty())
            {
                existing.supported_efforts = Some(levels);
            }
            if existing.default_effort.is_none() && fb.default_effort.is_some() {
                existing.default_effort = fb.default_effort;
            }
            for (eff, label) in fb.effort_labels {
                existing.effort_labels.entry(eff).or_insert(label);
            }
        } else {
            merged.push(fb);
        }
    }
    merged
}

/// Split an Antigravity (`agy`) model ID into `(base_family, effort_suffix)` when it ends
/// with a known reasoning effort suffix (`-low`, `-medium`, `-high`, `-xhigh`, `-max`).
pub fn split_agy_effort_suffix(model_id: &str) -> Option<(&str, &'static str)> {
    let trimmed = model_id.trim();
    for &eff in AGY_EFFORT_ORDER {
        if let Some(base) = trimmed.strip_suffix(eff).and_then(|p| p.strip_suffix('-'))
            && !base.is_empty()
        {
            return Some((base, eff));
        }
    }
    None
}

/// Strip a trailing ` (<Effort>)` tier suffix from an Antigravity (`agy`) display label.
fn strip_agy_effort_label_suffix(label: &str, eff: &str) -> String {
    let trimmed = label.trim();
    if let Some(prefix) = trimmed.strip_suffix(')')
        && let Some((base, inner)) = prefix.rsplit_once(" (")
        && inner.trim().eq_ignore_ascii_case(eff)
        && !base.trim().is_empty()
    {
        return base.trim().to_owned();
    }
    trimmed.to_owned()
}

/// Collapse flat `agy models` tier-suffixed entries into base-model families with exact
/// `supported_efforts` and `effort_labels`, while collapsing all legacy orchestrator slugs into
/// a single unified `orchestrator` mode entry:
/// - Multi-variant families (`gemini-4-carbon-{low,medium,high}` -> `gemini-4-carbon`,
///   `gemini-4-hydrogen-{low,medium,high,xhigh}` -> `gemini-4-hydrogen`) collapse into one
///   base entry with sorted `supported_efforts` and preserved exact display labels.
/// - Orchestrator presets (`gemini-pro-orchestrator*` or `"orchestrator"`) collapse into a single
///   effort-less `"orchestrator"` mode option.
/// - Single fixed-tier models (`gpt-oss-120b-medium`) stay standalone with `Some(vec![])`.
pub fn collapse_agy_models(models: Vec<ModelOption>) -> Vec<ModelOption> {
    let mut family_efforts: BTreeMap<String, Vec<&'static str>> = BTreeMap::new();
    let mut family_effort_labels: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut family_default_efforts: BTreeMap<String, String> = BTreeMap::new();
    let mut unsuffixed_labels: BTreeMap<String, String> = BTreeMap::new();
    for opt in &models {
        let id = opt.id.trim();
        if id.is_empty()
            || is_orchestrator_model_id(id)
            || id.to_ascii_lowercase().contains("orchestrator")
        {
            continue;
        }
        let def_eff = opt
            .default_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some((base, eff)) = split_agy_effort_suffix(id) {
            let entry = family_efforts.entry(base.to_owned()).or_default();
            if !entry.contains(&eff) {
                entry.push(eff);
            }
            if !opt.label.trim().is_empty() {
                family_effort_labels
                    .entry(base.to_owned())
                    .or_default()
                    .insert(eff.to_owned(), opt.label.trim().to_owned());
            }
            if let Some(de) = def_eff {
                family_default_efforts.entry(base.to_owned()).or_insert(de);
            }
        } else {
            if !opt.label.trim().is_empty() {
                unsuffixed_labels
                    .entry(id.to_owned())
                    .or_insert_with(|| opt.label.trim().to_owned());
            }
            if let Some(de) = def_eff {
                family_default_efforts.insert(id.to_owned(), de);
            }
            if !opt.effort_labels.is_empty() {
                let map = family_effort_labels.entry(id.to_owned()).or_default();
                for (eff, label) in &opt.effort_labels {
                    map.entry(eff.clone()).or_insert_with(|| label.clone());
                }
            }
        }
    }
    for list in family_efforts.values_mut() {
        list.sort_by_key(|eff| {
            AGY_EFFORT_ORDER
                .iter()
                .position(|candidate| candidate == eff)
                .unwrap_or(usize::MAX)
        });
    }

    let mut out = Vec::with_capacity(models.len());
    let mut seen_families = BTreeSet::new();
    let mut seen_orchestrator = false;
    for opt in models {
        let id = opt.id.trim().to_owned();
        if id.is_empty() {
            continue;
        }
        if is_orchestrator_model_id(&id) || id.to_ascii_lowercase().contains("orchestrator") {
            if !seen_orchestrator {
                seen_orchestrator = true;
                out.push(ModelOption {
                    id: ORCHESTRATOR_MODEL_ID.to_owned(),
                    label: "Orchestrator (Planner + Worker)".to_owned(),
                    supported_efforts: Some(Vec::new()),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                });
            }
            continue;
        }
        if let Some((base, eff)) = split_agy_effort_suffix(&id) {
            let siblings = family_efforts.get(base).map(Vec::as_slice).unwrap_or(&[]);
            if siblings.len() > 1 {
                if seen_families.insert(base.to_owned()) {
                    let label = unsuffixed_labels
                        .get(base)
                        .cloned()
                        .unwrap_or_else(|| strip_agy_effort_label_suffix(&opt.label, eff));
                    out.push(ModelOption {
                        id: base.to_owned(),
                        label,
                        supported_efforts: Some(siblings.iter().map(|s| (*s).to_owned()).collect()),
                        default_effort: family_default_efforts.remove(base),
                        effort_labels: family_effort_labels.remove(base).unwrap_or_default(),
                    });
                }
            } else if seen_families.insert(id.clone()) {
                out.push(ModelOption {
                    id,
                    label: opt.label.trim().to_owned(),
                    supported_efforts: Some(Vec::new()),
                    default_effort: None,
                    effort_labels: opt.effort_labels,
                });
            }
        } else if let Some(siblings) = family_efforts.get(&id)
            && siblings.len() > 1
        {
            if seen_families.insert(id.clone()) {
                out.push(ModelOption {
                    id: id.clone(),
                    label: opt.label.trim().to_owned(),
                    supported_efforts: Some(siblings.iter().map(|s| (*s).to_owned()).collect()),
                    default_effort: opt
                        .default_effort
                        .or_else(|| family_default_efforts.remove(&id)),
                    effort_labels: family_effort_labels
                        .remove(&id)
                        .unwrap_or(opt.effort_labels),
                });
            }
        } else if seen_families.insert(id.clone()) {
            let preserved = opt
                .supported_efforts
                .filter(|levels| !levels.is_empty())
                .unwrap_or_default();
            let default_effort = if preserved.is_empty() {
                None
            } else {
                opt.default_effort
                    .or_else(|| family_default_efforts.remove(&id))
            };
            let labels = family_effort_labels
                .remove(&id)
                .unwrap_or(opt.effort_labels);
            out.push(ModelOption {
                id,
                label: opt.label.trim().to_owned(),
                supported_efforts: Some(preserved),
                default_effort,
                effort_labels: labels,
            });
        }
    }
    out
}

fn filter_agy_role_models(models: &[ModelOption], preferred_ids: &[&str]) -> Vec<ModelOption> {
    let mut out = Vec::with_capacity(models.len());
    let mut seen = BTreeSet::new();
    let is_selectable = |opt: &ModelOption| {
        let id = opt.id.trim();
        !id.is_empty()
            && !is_orchestrator_model_id(id)
            && !id.to_ascii_lowercase().contains("orchestrator")
    };
    for id in preferred_ids {
        if let Some(m) = models
            .iter()
            .find(|opt| opt.id == *id && is_selectable(opt))
            && seen.insert(m.id.clone())
        {
            out.push(m.clone());
        }
    }
    for m in models {
        if is_selectable(m) && seen.insert(m.id.clone()) {
            out.push(m.clone());
        }
    }
    out
}

pub fn agy_orchestrator_planner_models(models: &[ModelOption]) -> Vec<ModelOption> {
    filter_agy_role_models(models, AGY_PLANNER_MODEL_IDS)
}

pub fn agy_orchestrator_worker_models(models: &[ModelOption]) -> Vec<ModelOption> {
    filter_agy_role_models(models, AGY_WORKER_MODEL_IDS)
}

pub fn default_agy_effort_for_model(models: &[ModelOption], model_id: &str) -> Option<String> {
    let mid = model_id.trim();
    if mid.is_empty() {
        return None;
    }
    let opt = models.iter().find(|m| m.id == mid)?;
    let levels = opt.supported_efforts.as_deref()?;
    for preferred in ["xhigh", "high", "medium", "low", "max"] {
        if levels.iter().any(|l| l == preferred) {
            return Some(preferred.to_owned());
        }
    }
    levels.first().cloned()
}

fn agy_effort_display_name(eff: &str) -> String {
    match eff.trim().to_ascii_lowercase().as_str() {
        "low" => "Low".to_owned(),
        "medium" => "Medium".to_owned(),
        "high" => "High".to_owned(),
        "xhigh" => "XHigh".to_owned(),
        "max" => "Max".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

/// Resolve an exact display label (e.g. `"Gemini 4 Neon (XHigh)"`) for an `agy` Orchestrator
/// role (`planner` or `executor`) from collapsed catalog options.
pub fn resolve_agy_orchestrator_role_label(
    models: &[ModelOption],
    model_id: &str,
    effort: Option<&str>,
) -> Option<String> {
    let mid = model_id.trim();
    if mid.is_empty() {
        return None;
    }
    if mid.contains(' ') || mid.contains('(') {
        return Some(mid.to_owned());
    }
    if let Some((base, suffix_eff)) = split_agy_effort_suffix(mid)
        && let Some(opt) = models.iter().find(|m| m.id == base)
    {
        return Some(
            opt.effort_labels
                .get(suffix_eff)
                .cloned()
                .unwrap_or_else(|| {
                    format!("{} ({})", opt.label, agy_effort_display_name(suffix_eff))
                }),
        );
    }
    if let Some(opt) = models.iter().find(|m| m.id == mid) {
        let cleaned_eff = effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let eff_supported = |eff: &str| {
            opt.effort_labels.contains_key(eff)
                || match &opt.supported_efforts {
                    None => true,
                    Some(levels) => levels.iter().any(|l| l == eff),
                }
        };
        let chosen_eff = cleaned_eff
            .filter(|e| eff_supported(e))
            .or_else(|| default_agy_effort_for_model(models, mid));
        if let Some(eff) = chosen_eff {
            return Some(
                opt.effort_labels.get(&eff).cloned().unwrap_or_else(|| {
                    format!("{} ({})", opt.label, agy_effort_display_name(&eff))
                }),
            );
        }
        return Some(opt.label.clone());
    }
    if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("{mid} ({})", agy_effort_display_name(eff)));
    }
    Some(mid.to_owned())
}

/// Resolve the supported reasoning effort levels for a given model on an Agent catalog entry.
/// Returns `None` when the Agent itself does not support effort flags, `Some([])` when the
/// chosen model explicitly does not support effort, or `Some(non_empty)` when supported.
pub fn model_supported_efforts(
    entry: &CatalogEntry,
    models: &[ModelOption],
    model_id: Option<&str>,
) -> Option<Vec<String>> {
    if entry.effort_args.is_empty() && entry.supported_efforts.is_empty() {
        return None;
    }
    let Some(mid) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(entry.supported_efforts.clone());
    };
    if let Some(opt) = models.iter().find(|m| m.id == mid)
        && let Some(effs) = &opt.supported_efforts
    {
        return Some(effs.clone());
    }
    if entry.id == "agy" {
        // Orchestrator models and already-suffixed tier slugs (such as `gemini-4-hydrogen-high`
        // or `gpt-oss-120b-medium`) do not accept `--effort` in `agy`.
        let lower = mid.to_ascii_lowercase();
        if lower.contains("orchestrator") || split_agy_effort_suffix(mid).is_some() {
            return Some(Vec::new());
        }
    }
    if entry.id == "claude" && mid.to_ascii_lowercase().contains("haiku") {
        return Some(Vec::new());
    }
    Some(entry.supported_efforts.clone())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CatalogEntry {
    pub id: String,
    pub display_name: String,
    pub binary: String,
    pub resumable: bool,
    pub argv: Vec<String>,
    pub resume_argv: Vec<String>,
    pub exit: ExitAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_instruction: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effort_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_models: Vec<ModelOption>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_orchestrator: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_backend: Option<AcpBackendKind>,
    #[serde(default)]
    pub orchestration_caps: RuntimeOrchestrationCaps,
}

impl CatalogEntry {
    pub fn to_preset_runtime(&self) -> RuntimeConfig {
        RuntimeConfig {
            id: self.id.clone(),
            name: Some(self.display_name.clone()),
            enabled: true,
            identity: false,
            preset: None,
            model: None,
            effort: None,
            orchestrator: None,
            role_instruction: String::new(),
            argv: Some(self.argv.clone()),
            resume_argv: (!self.resume_argv.is_empty()).then(|| self.resume_argv.clone()),
            exit: Some(self.exit.clone()),
            session_instruction: self.session_instruction.clone(),
        }
    }
}

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

fn m(items: &[(&str, &str)]) -> Vec<ModelOption> {
    items
        .iter()
        .map(|(id, label)| ModelOption {
            id: (*id).to_owned(),
            label: (*label).to_owned(),
            supported_efforts: None,
            default_effort: None,
            effort_labels: BTreeMap::new(),
        })
        .collect()
}

fn agy_default_models() -> Vec<ModelOption> {
    let list = m(&[
        ("gemini-4-neon-high", "Gemini Neon (High)"),
        ("gemini-4-neon-xhigh", "Gemini Neon (XHigh)"),
        ("gemini-4-neon-medium", "Gemini Neon (Medium)"),
        ("gemini-4-neon-low", "Gemini Neon (Low)"),
        ("gemini-4-carbon-high", "Gemini Carbon (High)"),
        ("gemini-4-carbon-medium", "Gemini Carbon (Medium)"),
        ("gemini-4-carbon-low", "Gemini Carbon (Low)"),
        ("gemini-helium-high", "Gemini Helium (High)"),
        ("gemini-helium-xhigh", "Gemini Helium (XHigh)"),
        ("gemini-helium-medium", "Gemini Helium (Medium)"),
        ("gemini-helium-low", "Gemini Helium (Low)"),
        ("gemini-4-argon-high", "Gemini 4 Argon (High)"),
        ("gemini-4-argon-medium", "Gemini 4 Argon (Medium)"),
        ("gemini-4-argon-low", "Gemini 4 Argon (Low)"),
        ("gemini-4-hydrogen-high", "Gemini Hydrogen (High)"),
        ("gemini-4-hydrogen-xhigh", "Gemini Hydrogen (XHigh)"),
        ("gemini-4-hydrogen-medium", "Gemini Hydrogen (Medium)"),
        ("gemini-4-hydrogen-low", "Gemini Hydrogen (Low)"),
        ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
        ("gemini-pro-orchestrator", "Orchestrator (Carbon)"),
        ("gemini-pro-orchestrator-argon", "Orchestrator (Argon)"),
        ("gemini-3.8-flash-high", "Gemini 3.8 Flash (High)"),
        ("gemini-3.8-flash-medium", "Gemini 3.8 Flash (Medium)"),
        ("gemini-3.8-flash-low", "Gemini 3.8 Flash (Low)"),
        ("claude-opus-5-5-high", "Claude Opus 5.5 (High)"),
        ("claude-opus-5-5-medium", "Claude Opus 5.5 (Medium)"),
        ("claude-opus-5-5-low", "Claude Opus 5.5 (Low)"),
        ("claude-sonnet-5-5-high", "Claude Sonnet 5.5 (High)"),
        ("claude-sonnet-5-5-medium", "Claude Sonnet 5.5 (Medium)"),
        ("claude-sonnet-5-5-low", "Claude Sonnet 5.5 (Low)"),
        ("gpt-oss-120b-medium", "GPT-OSS 120B (Medium)"),
    ]);
    collapse_agy_models(list)
}

fn bind_session_instruction(env_var: &str) -> String {
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../prompts/profiles/bind_session.txt"
    ))
    .trim_end()
    .replace("{{env_var}}", env_var)
}

/// Returns all 24 built-in Herdr CLI agents in recommended onboarding order.
pub fn builtin_catalog() -> Vec<CatalogEntry> {
    let mut entries = vec![
        CatalogEntry {
            id: "codex".into(),
            display_name: "Codex".into(),
            binary: "codex".into(),
            resumable: true,
            argv: s(&[
                "codex",
                "--no-daemon",
                "--sandbox",
                "workspace-write",
                "--add-dir",
                "{home}",
                "{prompt}",
            ]),
            resume_argv: s(&[
                "codex",
                "--no-daemon",
                "--sandbox",
                "workspace-write",
                "--add-dir",
                "{home}",
                "resume",
                "{session_id}",
                "{prompt}",
            ]),
            exit: ExitAction::Input {
                text: "/exit".into(),
            },
            session_instruction: Some(bind_session_instruction("CODEX_THREAD_ID")),
            model_args: s(&["-m", "{model}"]),
            effort_args: s(&["-c", "model_reasoning_effort=\"{effort}\""]),
            supported_efforts: s(&["low", "medium", "high", "xhigh", "max"]),
            default_models: m(&[
                ("gpt-6.1-sol", "GPT-6.1-Sol"),
                ("gpt-6-astra", "GPT-6-Astra"),
                ("gpt-6.1-terra", "GPT-6.1 Terra"),
                ("gpt-5.4", "GPT-5.4"),
                ("gpt-5.3-codex", "GPT-5.3 Codex"),
            ]),
            supports_orchestrator: false,
            acp_backend: Some(AcpBackendKind::Codex),
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "claude".into(),
            display_name: "Claude Code".into(),
            binary: "claude".into(),
            resumable: true,
            argv: s(&["claude", "--session-id", "{session_id}", "{prompt}"]),
            resume_argv: s(&["claude", "--resume", "{session_id}", "{prompt}"]),
            exit: ExitAction::Input {
                text: "/exit".into(),
            },
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: s(&["--effort", "{effort}"]),
            supported_efforts: s(&["low", "medium", "high", "xhigh", "max"]),
            default_models: vec![
                ModelOption {
                    id: "opus".into(),
                    label: "Claude Opus (Latest)".into(),
                    supported_efforts: None,
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                },
                ModelOption {
                    id: "sonnet".into(),
                    label: "Claude Sonnet (Latest)".into(),
                    supported_efforts: None,
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                },
                ModelOption {
                    id: "haiku".into(),
                    label: "Claude Haiku (Latest)".into(),
                    supported_efforts: Some(Vec::new()),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                },
                ModelOption {
                    id: "fable".into(),
                    label: "Claude Fable (Latest)".into(),
                    supported_efforts: None,
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                },
            ],
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "agy".into(),
            display_name: "Antigravity".into(),
            binary: "agy".into(),
            resumable: true,
            argv: s(&[
                "agy",
                "--add-dir",
                "{home}",
                "--add-dir",
                "{cwd}",
                "--add-dir",
                "{project_dir}",
                "--settings",
                "{agy_trusted_settings}",
                "-i",
                "{prompt}",
            ]),
            resume_argv: s(&[
                "agy",
                "--add-dir",
                "{home}",
                "--add-dir",
                "{cwd}",
                "--add-dir",
                "{project_dir}",
                "--settings",
                "{agy_trusted_settings}",
                "--conversation",
                "{session_id}",
                "-i",
                "{prompt}",
            ]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: s(&["--effort", "{effort}"]),
            supported_efforts: s(&["low", "medium", "high", "xhigh", "max"]),
            default_models: agy_default_models(),
            supports_orchestrator: true,
            acp_backend: Some(AcpBackendKind::Agy),
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "gemini".into(),
            display_name: "Gemini CLI".into(),
            binary: "gemini".into(),
            resumable: true,
            argv: s(&[
                "gemini",
                "--include-directories",
                "{home}",
                "--session-id",
                "{session_id}",
                "-i",
                "{prompt}",
            ]),
            resume_argv: s(&[
                "gemini",
                "--include-directories",
                "{home}",
                "--resume",
                "{session_id}",
                "-i",
                "{prompt}",
            ]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: m(&[
                ("gemini-2.5-pro", "Gemini 2.5 Pro"),
                ("gemini-2.5-flash", "Gemini 2.5 Flash"),
            ]),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "opencode".into(),
            display_name: "OpenCode".into(),
            binary: "opencode".into(),
            resumable: true,
            argv: s(&["opencode", "--prompt", "{prompt}"]),
            resume_argv: s(&[
                "opencode",
                "--session",
                "{session_id}",
                "--prompt",
                "{prompt}",
            ]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: s(&["--variant", "{effort}"]),
            supported_efforts: s(&["low", "medium", "high", "max"]),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "cursor".into(),
            display_name: "Cursor Agent".into(),
            binary: "cursor-agent".into(),
            resumable: true,
            argv: s(&["cursor-agent", "{prompt}"]),
            resume_argv: s(&["cursor-agent", "--resume", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "pi".into(),
            display_name: "Pi".into(),
            binary: "pi".into(),
            resumable: true,
            argv: s(&["pi", "{prompt}"]),
            resume_argv: s(&["pi", "--session", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: s(&["--thinking", "{effort}"]),
            supported_efforts: s(&["low", "medium", "high", "xhigh"]),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: Some(AcpBackendKind::Pi),
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "omp".into(),
            display_name: "Omp".into(),
            binary: "omp".into(),
            resumable: true,
            argv: s(&["omp", "{prompt}"]),
            resume_argv: s(&["omp", "--resume={session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "copilot".into(),
            display_name: "GitHub Copilot".into(),
            binary: "copilot".into(),
            resumable: true,
            argv: s(&["copilot", "-i", "{prompt}"]),
            resume_argv: s(&["copilot", "--resume={session_id}", "-i", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "droid".into(),
            display_name: "Droid".into(),
            binary: "droid".into(),
            resumable: true,
            argv: s(&["droid", "{prompt}"]),
            resume_argv: s(&["droid", "--resume", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "amp".into(),
            display_name: "Amp".into(),
            binary: "amp".into(),
            resumable: false,
            argv: s(&["amp", "{prompt}"]),
            resume_argv: Vec::new(),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: Vec::new(),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "kimi".into(),
            display_name: "Kimi".into(),
            binary: "kimi".into(),
            resumable: true,
            argv: s(&["kimi", "{prompt}"]),
            resume_argv: s(&["kimi", "--session", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "kiro".into(),
            display_name: "Kiro".into(),
            binary: "kiro-cli".into(),
            resumable: false,
            argv: s(&["kiro-cli", "{prompt}"]),
            resume_argv: Vec::new(),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "qwen".into(),
            display_name: "Qwen Code".into(),
            binary: "qwen".into(),
            resumable: true,
            argv: s(&["qwen", "-i", "{prompt}"]),
            resume_argv: s(&["qwen", "--resume", "{session_id}", "-i", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "devin".into(),
            display_name: "Devin".into(),
            binary: "devin".into(),
            resumable: true,
            argv: s(&["devin", "{prompt}"]),
            resume_argv: s(&["devin", "--resume", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: Vec::new(),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "cline".into(),
            display_name: "Cline".into(),
            binary: "cline".into(),
            resumable: false,
            argv: s(&["cline", "{prompt}"]),
            resume_argv: Vec::new(),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: Vec::new(),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "grok".into(),
            display_name: "Grok".into(),
            binary: "grok".into(),
            resumable: true,
            argv: s(&["grok", "{prompt}"]),
            resume_argv: s(&["grok", "--resume", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "hermes".into(),
            display_name: "Hermes".into(),
            binary: "hermes".into(),
            resumable: true,
            argv: s(&["hermes", "{prompt}"]),
            resume_argv: s(&["hermes", "--resume", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "kilo".into(),
            display_name: "Kilo".into(),
            binary: "kilo".into(),
            resumable: true,
            argv: s(&["kilo", "{prompt}"]),
            resume_argv: s(&["kilo", "--session", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "qodercli".into(),
            display_name: "Qoder".into(),
            binary: "qodercli".into(),
            resumable: true,
            argv: s(&["qodercli", "{prompt}"]),
            resume_argv: s(&["qodercli", "--resume", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "letta".into(),
            display_name: "Letta".into(),
            binary: "letta".into(),
            resumable: true,
            argv: s(&["letta", "{prompt}"]),
            resume_argv: s(&["letta", "--conversation", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["-m", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "mastracode".into(),
            display_name: "Mastra Code".into(),
            binary: "mastracode".into(),
            resumable: true,
            argv: s(&["mastracode", "{prompt}"]),
            resume_argv: s(&["mastracode", "--thread", "{session_id}", "{prompt}"]),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: s(&["--model", "{model}"]),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "maki".into(),
            display_name: "Maki".into(),
            binary: "maki".into(),
            resumable: false,
            argv: s(&["maki", "{prompt}"]),
            resume_argv: Vec::new(),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: Vec::new(),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
        CatalogEntry {
            id: "muse".into(),
            display_name: "Muse".into(),
            binary: "muse".into(),
            resumable: false,
            argv: s(&["muse", "{prompt}"]),
            resume_argv: Vec::new(),
            exit: ExitAction::Manual,
            session_instruction: None,
            model_args: Vec::new(),
            effort_args: Vec::new(),
            supported_efforts: Vec::new(),
            default_models: Vec::new(),
            supports_orchestrator: false,
            acp_backend: None,
            orchestration_caps: RuntimeOrchestrationCaps::default(),
        },
    ];
    for entry in &mut entries {
        entry.orchestration_caps = RuntimeOrchestrationCaps::for_catalog_id(&entry.id);
    }
    entries
}

/// Friendly display name for a known built-in preset or binary.
pub fn display_name(id_or_binary: &str) -> Option<&'static str> {
    match id_or_binary {
        "codex" => Some("Codex"),
        "claude" => Some("Claude Code"),
        "agy" | "antigravity" => Some("Antigravity"),
        "gemini" => Some("Gemini CLI"),
        "opencode" => Some("OpenCode"),
        "cursor" | "cursor-agent" => Some("Cursor Agent"),
        "pi" => Some("Pi"),
        "omp" => Some("Omp"),
        "copilot" => Some("GitHub Copilot"),
        "droid" => Some("Droid"),
        "amp" => Some("Amp"),
        "kimi" => Some("Kimi"),
        "kiro" | "kiro-cli" => Some("Kiro"),
        "qwen" => Some("Qwen Code"),
        "devin" => Some("Devin"),
        "cline" => Some("Cline"),
        "grok" => Some("Grok"),
        "hermes" => Some("Hermes"),
        "kilo" => Some("Kilo"),
        "qodercli" => Some("Qoder"),
        "letta" => Some("Letta"),
        "mastracode" => Some("Mastra Code"),
        "maki" => Some("Maki"),
        "muse" => Some("Muse"),
        _ => None,
    }
}

/// Build a [`RuntimeConfig`] backed by a Herdr runtime template (`terminal.run` accepts template name in `argv[0]`).
pub fn herdr_template_runtime(template_name: &str) -> RuntimeConfig {
    RuntimeConfig {
        id: format!("herdr-{template_name}"),
        name: Some(format!("Herdr · {template_name}")),
        enabled: true,
        identity: false,
        preset: Some(format!("herdr:{template_name}")),
        model: None,
        effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        argv: Some(vec![template_name.to_owned(), "{prompt}".into()]),
        resume_argv: None,
        exit: Some(ExitAction::Manual),
        session_instruction: None,
    }
}

/// Look up catalog metadata (`model_args`, `effort_args`, `supported_efforts`, `default_models`)
/// for a runtime's preset or launch binary.
pub fn catalog_entry_for_runtime(runtime: &RuntimeConfig) -> Option<CatalogEntry> {
    let list = builtin_catalog();
    if let Some(preset) = runtime.preset.as_deref() {
        let key = preset.strip_prefix("herdr:").unwrap_or(preset);
        if let Some(hit) = list.iter().find(|e| e.id == key || e.binary == key) {
            return Some(hit.clone());
        }
    }
    if !runtime.is_identity()
        && let Some(hit) = list.iter().find(|e| e.id == runtime.id)
    {
        return Some(hit.clone());
    }
    let bin = runtime.command_name();
    list.into_iter().find(|e| e.binary == bin || e.id == bin)
}

/// Identify a running interactive Agent CLI from Herdr push metadata (`foreground` and `status`).
///
/// Relies strictly on data pushed in Herdr `Terminal` snapshots and `foreground` / `status` events.
/// Returns a canonical catalog ID (`"codex"`, `"claude"`, `"agy"`, etc.) when a known Agent CLI is
/// active in the foreground, or `None` when the terminal is finished, at an interactive shell
/// prompt, or running a non-Agent command.
pub fn identify_herdr_agent(value: &serde_json::Value) -> Option<&'static str> {
    if value["state"] == "finished" {
        return None;
    }
    let fg = value.get("foreground").filter(|v| v.is_object());
    let fg_name = fg.and_then(|v| v["name"].as_str());
    let fg_argv: Vec<&str> = fg
        .and_then(|v| v["argv"].as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let status_app = value
        .get("status")
        .filter(|v| v.is_object())
        .and_then(|v| v["app"].as_str());
    identify_agent_process(status_app, fg_name, &fg_argv)
}

/// Pure classifier for a terminal's active foreground process and optional OSC 7501 `status.app`.
pub fn identify_agent_process(
    status_app: Option<&str>,
    fg_name: Option<&str>,
    fg_argv: &[&str],
) -> Option<&'static str> {
    if let Some(id) = match_foreground_argv(fg_argv) {
        return Some(id);
    }
    if let Some(name) = fg_name
        && let Some(id) = match_agent_binary_token(name)
    {
        return Some(id);
    }
    // Interactive shells retain the last OSC 7501 `status` emitted by an exited child until the
    // next OSC 7501 event. Never surface a stale `status.app` once foreground returns to a shell
    // or is clearly running an unrelated non-wrapper binary.
    let fg_head = fg_argv
        .first()
        .copied()
        .or(fg_name)
        .map(clean_program_basename);
    if let Some(head) = fg_head.as_deref()
        && is_interactive_shell(head)
        && !shell_has_inline_command(fg_argv)
    {
        return None;
    }
    if let Some(app) = status_app {
        let can_trust_status = match fg_head.as_deref() {
            None => true,
            Some(head) => is_runtime_or_wrapper(head) || match_agent_binary_token(head).is_some(),
        };
        if can_trust_status && let Some(id) = match_status_app(app) {
            return Some(id);
        }
    }
    None
}

fn match_foreground_argv(argv: &[&str]) -> Option<&'static str> {
    let mut idx = 0;
    while idx < argv.len() {
        let token = argv[idx].trim();
        if token.is_empty() {
            idx += 1;
            continue;
        }
        let base = clean_program_basename(token);
        if is_env_launcher(&base) {
            idx += 1;
            while idx < argv.len() {
                let arg = argv[idx].trim();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if arg == "-S"
                    || arg == "--split-string"
                    || arg == "-u"
                    || arg == "--unset"
                    || arg == "-C"
                    || arg == "--chdir"
                {
                    idx += 2;
                    continue;
                }
                if arg.starts_with('-') || arg.contains('=') {
                    idx += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if is_package_exec_launcher(&base) {
            idx += 1;
            if matches!(base.as_str(), "npm" | "pnpm" | "yarn")
                && idx < argv.len()
                && matches!(argv[idx].trim(), "exec" | "dlx")
            {
                idx += 1;
            } else if base == "uv"
                && idx + 1 < argv.len()
                && argv[idx].trim() == "tool"
                && argv[idx + 1].trim() == "run"
            {
                idx += 2;
            } else if base == "deno" && idx < argv.len() && argv[idx].trim() == "run" {
                idx += 1;
            }
            while idx < argv.len() {
                let arg = argv[idx].trim();
                if arg == "--" {
                    return argv.get(idx + 1).and_then(|target| {
                        let t = target.trim();
                        match_agent_path_or_package(t)
                            .or_else(|| match_agent_binary_token(&clean_program_basename(t)))
                    });
                }
                if matches!(arg, "-p" | "--package") {
                    if let Some(pkg) = argv.get(idx + 1)
                        && let Some(id) = match_agent_path_or_package(pkg)
                    {
                        return Some(id);
                    }
                    idx += 2;
                    continue;
                }
                if let Some(pkg) = arg
                    .strip_prefix("--package=")
                    .or_else(|| arg.strip_prefix("-p="))
                    && let Some(id) = match_agent_path_or_package(pkg)
                {
                    return Some(id);
                }
                if arg.starts_with('-') {
                    idx += 1;
                    continue;
                }
                return match_agent_path_or_package(arg)
                    .or_else(|| match_agent_binary_token(&clean_program_basename(arg)));
            }
            return None;
        }
        if is_script_interpreter(&base) {
            idx += 1;
            while idx < argv.len() {
                let arg = argv[idx].trim();
                if arg == "--" {
                    return argv.get(idx + 1).and_then(|target| {
                        let t = target.trim();
                        match_agent_path_or_package(t)
                            .or_else(|| match_agent_binary_token(&clean_program_basename(t)))
                    });
                }
                if matches!(arg, "-c" | "-e" | "--eval" | "-p" | "--print") {
                    return None;
                }
                if arg == "-m" {
                    return argv
                        .get(idx + 1)
                        .and_then(|m| match_python_module(m.trim()));
                }
                if interpreter_flag_takes_value(&base, arg) {
                    idx += 2;
                    continue;
                }
                if arg.starts_with('-') {
                    idx += 1;
                    continue;
                }
                return match_agent_path_or_package(arg)
                    .or_else(|| match_agent_binary_token(&clean_program_basename(arg)));
            }
            return None;
        }
        if is_interactive_shell(&base) {
            for (pos, raw) in argv.iter().enumerate().skip(idx + 1) {
                let arg = raw.trim();
                if (arg == "-c"
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg.ends_with('c')))
                    && let Some(cmd) = argv.get(pos + 1)
                {
                    let parts: Vec<&str> = cmd.split_whitespace().collect();
                    return match_foreground_argv(&parts);
                }
            }
            return None;
        }
        return match_agent_binary_token(&base).or_else(|| match_agent_path_or_package(token));
    }
    None
}

fn clean_program_basename(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    let file = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let no_login = file.strip_prefix('-').unwrap_or(file);
    let lower = no_login.to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1", ".mjs", ".cjs", ".js", ".py"] {
        if let Some(stem) = lower.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return stem.to_owned();
        }
    }
    lower
}

fn strip_arch_or_version_suffix(name: &str) -> &str {
    // Handle packaged Mach-O / release binaries such as `grok-1.0.4-macos-aarch64` or `claude-2.1.0`.
    if let Some((head, tail)) = name.split_once('-')
        && tail
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || matches!(tail, "macos" | "darwin" | "linux"))
    {
        return head;
    }
    name
}

fn match_agent_binary_token(raw: &str) -> Option<&'static str> {
    let base = clean_program_basename(raw);
    let candidates = [base.as_str(), strip_arch_or_version_suffix(&base)];
    for candidate in candidates {
        let hit = match candidate {
            "codex" => Some("codex"),
            "claude" | "claude-code" => Some("claude"),
            "agy" | "antigravity" | "antigravity-cli" => Some("agy"),
            "gemini" | "gemini-cli" => Some("gemini"),
            "opencode" | "opencode-ai" => Some("opencode"),
            "cursor-agent" => Some("cursor"),
            "pi" | "pi-coding-agent" => Some("pi"),
            "omp" => Some("omp"),
            "copilot" | "github-copilot-cli" => Some("copilot"),
            "droid" => Some("droid"),
            "amp" => Some("amp"),
            "kimi" | "kimi-cli" => Some("kimi"),
            "kiro" | "kiro-cli" | "kiro-cli-chat" => Some("kiro"),
            "qwen" | "qwen-code" => Some("qwen"),
            "devin" | "devin-cli" => Some("devin"),
            "cline" | "cline-cli" => Some("cline"),
            "grok" | "grok-cli" => Some("grok"),
            "hermes" | "hermes-agent" => Some("hermes"),
            "kilo" | "kilocode" => Some("kilo"),
            "qodercli" | "qoder" => Some("qodercli"),
            "letta" | "letta-code" => Some("letta"),
            "mastracode" => Some("mastracode"),
            "maki" => Some("maki"),
            "muse" => Some("muse"),
            _ => None,
        };
        if hit.is_some() {
            return hit;
        }
    }
    None
}

fn match_status_app(raw: &str) -> Option<&'static str> {
    let norm = raw.trim().to_ascii_lowercase();
    let norm = norm.strip_prefix("herdr:").unwrap_or(&norm);
    match norm {
        "cursor" | "cursor-agent" => Some("cursor"),
        "mastra" | "mastracode" | "mastra code" => Some("mastracode"),
        "claude code" => Some("claude"),
        "gemini cli" => Some("gemini"),
        "qwen code" => Some("qwen"),
        "github copilot" => Some("copilot"),
        other => match_agent_binary_token(other),
    }
}

fn match_python_module(module: &str) -> Option<&'static str> {
    let root = module
        .split('.')
        .next()
        .unwrap_or(module)
        .to_ascii_lowercase();
    match root.as_str() {
        "kimi_cli" | "kimi" => Some("kimi"),
        "aider" => None,
        "letta" | "letta_code" => Some("letta"),
        "hermes" | "hermes_agent" => Some("hermes"),
        other => match_agent_binary_token(other),
    }
}

fn match_agent_path_or_package(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    let norm = trimmed.replace('\\', "/").to_ascii_lowercase();
    // Scoped package / Homebrew Cellar / Caskroom / virtualenv script path patterns.
    let without_ver = strip_package_version(&norm);
    for needle in [without_ver, norm.as_str()] {
        for (pattern, id) in [
            ("@openai/codex", "codex"),
            ("@anthropic-ai/claude-code", "claude"),
            ("@google/gemini-cli", "gemini"),
            ("@qwen-code/qwen-code", "qwen"),
            ("@mariozechner/pi-coding-agent", "pi"),
            ("@sourcegraph/amp", "amp"),
            ("@github/copilot", "copilot"),
            ("@vibe-kit/grok-cli", "grok"),
            ("@kilocode/cli", "kilo"),
            ("@letta-ai/letta-code", "letta"),
            ("opencode-ai", "opencode"),
            ("antigravity-cli", "agy"),
            ("kimi-cli", "kimi"),
            ("kiro-cli", "kiro"),
            ("qwen-code", "qwen"),
            ("claude-code", "claude"),
            ("gemini-cli", "gemini"),
            ("cursor-agent", "cursor"),
            ("qodercli", "qodercli"),
            ("mastracode", "mastracode"),
        ] {
            if contains_path_segment_or_pkg(needle, pattern) {
                return Some(id);
            }
        }
    }
    let base = clean_program_basename(trimmed);
    if !matches!(
        base.as_str(),
        "index" | "cli" | "main" | "bin" | "run" | "bundle" | "dist"
    ) {
        return match_agent_binary_token(&base);
    }
    None
}

fn strip_package_version(spec: &str) -> &str {
    if let Some(rest) = spec.strip_prefix('@') {
        if let Some(at) = rest.find('@') {
            return &spec[..at + 1];
        }
        spec
    } else if let Some((pkg, _)) = spec.split_once('@') {
        pkg
    } else {
        spec
    }
}

fn contains_path_segment_or_pkg(haystack: &str, pattern: &str) -> bool {
    if haystack == pattern {
        return true;
    }
    if let Some(idx) = haystack.find(pattern) {
        let before_ok = idx == 0 || matches!(haystack.as_bytes()[idx - 1], b'/' | b':');
        let end = idx + pattern.len();
        let after_ok =
            end == haystack.len() || matches!(haystack.as_bytes()[end], b'/' | b'@' | b':');
        return before_ok && after_ok;
    }
    false
}

fn is_env_launcher(base: &str) -> bool {
    matches!(base, "env" | "nohup" | "caffeinate" | "nice" | "arch")
}

fn is_package_exec_launcher(base: &str) -> bool {
    matches!(
        base,
        "npx" | "bunx" | "pnpx" | "uvx" | "npm" | "pnpm" | "yarn" | "uv"
    )
}

fn is_script_interpreter(base: &str) -> bool {
    matches!(base, "node" | "nodejs" | "bun" | "deno")
        || base == "python"
        || base.strip_prefix("python").is_some_and(|rest| {
            !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
}

fn interpreter_flag_takes_value(base: &str, flag: &str) -> bool {
    if flag.contains('=') {
        return false;
    }
    match base {
        "node" | "nodejs" | "bun" => matches!(
            flag,
            "-r" | "--require"
                | "--import"
                | "--loader"
                | "--experimental-loader"
                | "--conditions"
                | "-C"
                | "--input-type"
                | "--watch-path"
                | "--env-file"
                | "--config"
        ),
        "deno" => matches!(flag, "-c" | "--config" | "--import-map" | "--lock"),
        _ => matches!(flag, "-W" | "-X"),
    }
}

fn is_runtime_or_wrapper(base: &str) -> bool {
    is_env_launcher(base) || is_package_exec_launcher(base) || is_script_interpreter(base)
}

fn is_interactive_shell(base: &str) -> bool {
    matches!(
        base,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "mksh"
            | "tcsh"
            | "csh"
            | "nu"
            | "nushell"
            | "pwsh"
            | "powershell"
            | "elvish"
            | "xonsh"
            | "login"
    )
}

fn shell_has_inline_command(argv: &[&str]) -> bool {
    argv.iter().skip(1).any(|raw| {
        let arg = raw.trim();
        arg == "-c" || (arg.starts_with('-') && !arg.starts_with("--") && arg.ends_with('c'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identifies_direct_and_packaged_agent_binaries() {
        assert_eq!(
            identify_agent_process(None, Some("agy"), &["/opt/homebrew/bin/agy"]),
            Some("agy")
        );
        assert_eq!(
            identify_agent_process(
                None,
                Some("codex"),
                &[
                    "/opt/homebrew/Caskroom/codex/0.167.2/bin/codex",
                    "--no-daemon"
                ]
            ),
            Some("codex")
        );
        assert_eq!(
            identify_agent_process(None, Some("claude"), &["claude", "--resume", "abc"]),
            Some("claude")
        );
        assert_eq!(
            identify_agent_process(
                None,
                Some("grok-1.0.4-macos-aarch64"),
                &["/opt/homebrew/Caskroom/grok-build/1.0.4/grok-1.0.4-macos-aarch64"]
            ),
            Some("grok")
        );
        assert_eq!(
            identify_agent_process(None, Some("cursor-agent"), &["cursor-agent"]),
            Some("cursor")
        );
        assert_eq!(
            identify_agent_process(None, Some("kiro-cli"), &["kiro-cli"]),
            Some("kiro")
        );
    }

    #[test]
    fn identifies_node_python_and_env_shebang_wrappers() {
        assert_eq!(
            identify_agent_process(
                None,
                Some("node"),
                &[
                    "/opt/homebrew/opt/node/bin/node",
                    "/opt/homebrew/Cellar/qwen-code/0.17.1/libexec/lib/node_modules/@qwen-code/qwen-code/cli.js"
                ]
            ),
            Some("qwen")
        );
        assert_eq!(
            identify_agent_process(
                None,
                Some("python3.12"),
                &[
                    "/opt/homebrew/Cellar/kimi-cli/1.46.0/libexec/bin/python",
                    "/opt/homebrew/Cellar/kimi-cli/1.46.0/libexec/bin/kimi"
                ]
            ),
            Some("kimi")
        );
        assert_eq!(
            identify_agent_process(
                None,
                Some("env"),
                &[
                    "/usr/bin/env",
                    "node",
                    "--no-warnings",
                    "/Users/dev/.nvm/lib/node_modules/@anthropic-ai/claude-code/cli.js"
                ]
            ),
            Some("claude")
        );
        assert_eq!(
            identify_agent_process(
                None,
                Some("npm"),
                &["npx", "-y", "@google/gemini-cli@latest"]
            ),
            Some("gemini")
        );
        assert_eq!(
            identify_agent_process(None, Some("npm"), &["npm", "exec", "--", "@openai/codex"]),
            Some("codex")
        );
    }

    #[test]
    fn clears_stale_osc_status_after_returning_to_shell_and_ignores_ordinary_commands() {
        // Stale OSC 7501 status retained on PTY after child exits back to zsh must NOT show an icon.
        assert_eq!(
            identify_agent_process(Some("codex"), Some("zsh"), &["/bin/zsh", "-l"]),
            None
        );
        assert_eq!(
            identify_agent_process(Some("claude"), Some("-zsh"), &["-zsh"]),
            None
        );
        // Active OSC 7501 status while running under node/python without identifiable script path works.
        assert_eq!(
            identify_agent_process(Some("codex"), Some("node"), &["node", "/tmp/bundle.js"]),
            Some("codex")
        );
        // Unrelated foreground tools never match, even if stale OSC 7501 status exists or editor `cursor` runs.
        assert_eq!(
            identify_agent_process(Some("codex"), Some("git"), &["git", "status"]),
            None
        );
        assert_eq!(
            identify_agent_process(None, Some("cursor"), &["cursor", "."]),
            None
        );
        assert_eq!(
            identify_agent_process(None, Some("vim"), &["vim", "README.md"]),
            None
        );
        assert_eq!(
            identify_agent_process(None, Some("python3"), &["python3", "scripts/build.py"]),
            None
        );
        // Finished Herdr terminal never reports an active agent.
        assert_eq!(
            identify_herdr_agent(&json!({
                "state": "finished",
                "status": {"app": "agy", "state": "working"},
                "foreground": {"name": "agy", "argv": ["agy"]}
            })),
            None
        );
    }

    #[test]
    fn collapses_agy_models_and_keeps_orchestrators_effortless() {
        let collapsed = collapse_agy_models(vec![
            ModelOption {
                id: "gemini-4-hydrogen-xhigh".into(),
                label: "Gemini 4 Hydrogen (XHigh)".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
            ModelOption {
                id: "gemini-4-hydrogen-high".into(),
                label: "Gemini 4 Hydrogen (High)".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
            ModelOption {
                id: "gemini-4-hydrogen".into(),
                label: "Gemini 4 Hydrogen".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
            ModelOption {
                id: "gemini-pro-orchestrator-neon".into(),
                label: "Orchestrator (Neon)".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
            ModelOption {
                id: "gemini-pro-orchestrator".into(),
                label: "Orchestrator (Carbon)".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
            ModelOption {
                id: "gemini-pro-orchestrator-argon".into(),
                label: "Orchestrator (Argon)".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
            ModelOption {
                id: "gpt-oss-120b-medium".into(),
                label: "GPT-OSS 120B (Medium)".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
        ]);

        assert_eq!(
            collapsed,
            vec![
                ModelOption {
                    id: "gemini-4-hydrogen".into(),
                    label: "Gemini 4 Hydrogen".into(),
                    supported_efforts: Some(vec!["high".into(), "xhigh".into()]),
                    default_effort: None,
                    effort_labels: BTreeMap::from([
                        ("high".into(), "Gemini 4 Hydrogen (High)".into()),
                        ("xhigh".into(), "Gemini 4 Hydrogen (XHigh)".into()),
                    ]),
                },
                ModelOption {
                    id: "orchestrator".into(),
                    label: "Orchestrator (Planner + Worker)".into(),
                    supported_efforts: Some(Vec::new()),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                },
                ModelOption {
                    id: "gpt-oss-120b-medium".into(),
                    label: "GPT-OSS 120B (Medium)".into(),
                    supported_efforts: Some(Vec::new()),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                },
            ]
        );
        // Re-running collapse_agy_models is idempotent.
        assert_eq!(collapse_agy_models(collapsed.clone()), collapsed);

        let catalog = builtin_catalog();
        let agy_entry = catalog.iter().find(|e| e.id == "agy").unwrap();
        assert!(agy_entry.supports_orchestrator);
        assert!(
            catalog
                .iter()
                .filter(|e| e.id != "agy")
                .all(|e| !e.supports_orchestrator)
        );
        assert_eq!(
            model_supported_efforts(agy_entry, &collapsed, Some("gemini-4-hydrogen")),
            Some(vec!["high".into(), "xhigh".into()])
        );
        assert_eq!(
            model_supported_efforts(agy_entry, &collapsed, Some("gemini-4-hydrogen-high")),
            Some(Vec::new())
        );
        assert_eq!(
            model_supported_efforts(agy_entry, &collapsed, Some("orchestrator")),
            Some(Vec::new())
        );
        assert_eq!(
            model_supported_efforts(agy_entry, &collapsed, Some("custom-orchestrator")),
            Some(Vec::new())
        );
    }

    #[test]
    fn agy_orchestrator_role_candidates_defaults_and_display_labels_resolve() {
        let agy_models = builtin_catalog()
            .into_iter()
            .find(|e| e.id == "agy")
            .unwrap()
            .default_models;

        let planners = agy_orchestrator_planner_models(&agy_models);
        let planner_ids: Vec<&str> = planners.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            &planner_ids[..5],
            &[
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-helium",
                "gemini-4-argon",
                "claude-opus-5-5",
            ]
        );
        assert!(planner_ids.contains(&"gemini-4-hydrogen"));
        assert!(planner_ids.contains(&"claude-sonnet-5-5"));
        assert!(!planner_ids.contains(&"orchestrator"));

        let workers = agy_orchestrator_worker_models(&agy_models);
        let worker_ids: Vec<&str> = workers.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            &worker_ids[..3],
            &["gemini-4-hydrogen", "gemini-helium", "claude-sonnet-5-5"]
        );
        assert!(worker_ids.contains(&"gemini-4-neon"));
        assert!(!worker_ids.contains(&"orchestrator"));

        assert_eq!(
            default_agy_effort_for_model(&agy_models, "gemini-4-neon").as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            default_agy_effort_for_model(&agy_models, "gemini-helium").as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            default_agy_effort_for_model(&agy_models, "claude-opus-5-5").as_deref(),
            Some("high")
        );
        assert_eq!(
            default_agy_effort_for_model(&agy_models, "gemini-4-hydrogen").as_deref(),
            Some("xhigh")
        );

        assert_eq!(
            resolve_agy_orchestrator_role_label(&agy_models, "gemini-4-neon", Some("xhigh"))
                .as_deref(),
            Some("Gemini Neon (XHigh)")
        );
        assert_eq!(
            resolve_agy_orchestrator_role_label(&agy_models, "gemini-helium", Some("high"))
                .as_deref(),
            Some("Gemini Helium (High)")
        );
        assert_eq!(
            resolve_agy_orchestrator_role_label(&agy_models, "claude-opus-5-5", None).as_deref(),
            Some("Claude Opus 5.5 (High)")
        );
        assert_eq!(
            resolve_agy_orchestrator_role_label(&agy_models, "gemini-4-hydrogen", Some("medium"))
                .as_deref(),
            Some("Gemini Hydrogen (Medium)")
        );
        assert_eq!(
            resolve_agy_orchestrator_role_label(&agy_models, "gemini-4-argon-low", None).as_deref(),
            Some("Gemini 4 Argon (Low)")
        );
        assert_eq!(
            resolve_agy_orchestrator_role_label(&agy_models, "Claude Opus 5.5 (High)", None)
                .as_deref(),
            Some("Claude Opus 5.5 (High)")
        );
    }
}
