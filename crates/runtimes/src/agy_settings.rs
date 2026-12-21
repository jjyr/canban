//! Read-only CLI runtime defaults adapters (currently `agy` `settings.json`).
//!
//! `codex app-server` and `pi-acp` already honor their own CLI user configs during
//! session initialization, whereas `agy acp --stdio` ignores `settings.json`'s `model`
//! and always advertises `gemini-4-neon-high`. This module provides a pure parser and a
//! host-only read adapter so Canban can honor `agy` user defaults when Canban's own
//! runtime default (`config.runtimes["agy"]`) is unset.

use crate::acp::AcpBackendKind;
use crate::agy_swarm::resolve_default_app_data_root;
use crate::catalog::{
    ModelOption, builtin_catalog, collapse_agy_models, merge_agy_models, split_agy_effort_suffix,
};
use canban_types::{
    ORCHESTRATOR_MODEL_ID, OrchestratorConfig, is_orchestrator_model_id,
    legacy_agy_orchestrator_preset,
};
use serde_json::Value;
use std::path::Path;

/// Resolved runtime-level defaults from a CLI settings adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeDefaults {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub orchestrator: Option<OrchestratorConfig>,
}

fn normalize_agy_display_key(raw: &str) -> String {
    let collapsed_ws = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = collapsed_ws.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("gemini 4 ") {
        format!("gemini {rest}")
    } else {
        lower
    }
}

fn normalize_effort_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "x-high" | "extra" | "extra high" | "max" => Some("xhigh"),
        "minimal" | "min" => Some("minimal"),
        _ => None,
    }
}

fn split_label_effort_suffix(raw: &str) -> Option<(&str, &'static str)> {
    let trimmed = raw.trim();
    let without_close = trimmed.strip_suffix(')')?;
    let open_idx = without_close.rfind('(')?;
    let base = without_close[..open_idx].trim();
    let eff_raw = without_close[open_idx + 1..].trim();
    if base.is_empty() {
        return None;
    }
    let eff = normalize_effort_name(eff_raw)?;
    Some((base, eff))
}

fn agy_effort_supported(opt: &ModelOption, effort: &str) -> bool {
    if opt.effort_labels.contains_key(effort) {
        return true;
    }
    match &opt.supported_efforts {
        None => true,
        Some(levels) => {
            levels.iter().any(|l| l.eq_ignore_ascii_case(effort))
                || (effort == "xhigh" && levels.iter().any(|l| l.eq_ignore_ascii_case("max")))
        }
    }
}

fn resolve_agy_model_and_effort(
    raw: &str,
    collapsed: &[ModelOption],
    allow_orchestrator: bool,
) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_orchestrator_model_id(trimmed) || lower.contains("orchestrator") {
        if allow_orchestrator {
            return Some((ORCHESTRATOR_MODEL_ID.to_owned(), None));
        }
        return None;
    }

    if let Some((base, eff)) = split_agy_effort_suffix(trimmed)
        && let Some(opt) = collapsed.iter().find(|m| m.id.eq_ignore_ascii_case(base))
    {
        let norm_eff = normalize_effort_name(eff).map(str::to_owned);
        return Some((opt.id.clone(), norm_eff));
    }

    if let Some(opt) = collapsed
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return Some((opt.id.clone(), None));
    }

    let target_key = normalize_agy_display_key(trimmed);
    for opt in collapsed {
        for (eff, lbl) in &opt.effort_labels {
            if normalize_agy_display_key(lbl) == target_key {
                let norm_eff = normalize_effort_name(eff)
                    .map(str::to_owned)
                    .unwrap_or_else(|| eff.clone());
                return Some((opt.id.clone(), Some(norm_eff)));
            }
        }
    }

    if let Some(opt) = collapsed
        .iter()
        .find(|m| normalize_agy_display_key(&m.label) == target_key)
    {
        return Some((opt.id.clone(), None));
    }

    if let Some((base_label, eff)) = split_label_effort_suffix(trimmed) {
        let base_key = normalize_agy_display_key(base_label);
        if let Some(opt) = collapsed.iter().find(|m| {
            normalize_agy_display_key(&m.label) == base_key || m.id.eq_ignore_ascii_case(base_label)
        }) {
            let chosen_eff = agy_effort_supported(opt, eff).then(|| eff.to_owned());
            return Some((opt.id.clone(), chosen_eff));
        }
    }

    None
}

fn legacy_orchestrator_preset_from_label(raw: &str) -> Option<OrchestratorConfig> {
    if let Some(preset) = legacy_agy_orchestrator_preset(raw) {
        return Some(preset);
    }
    let lower = raw.trim().to_ascii_lowercase();
    if !lower.contains("orchestrator") {
        return None;
    }
    if lower.contains("carbon") {
        return legacy_agy_orchestrator_preset("gemini-pro-orchestrator");
    }
    if lower.contains("argon") {
        return legacy_agy_orchestrator_preset("gemini-pro-orchestrator-argon");
    }
    if lower.contains("neon") {
        return legacy_agy_orchestrator_preset("gemini-pro-orchestrator-neon");
    }
    None
}

/// Pure, deterministic parser for `agy`'s `settings.json` (`model` + `orchestrator.{planner,executor}`).
///
/// Only returns `orchestrator` when `model` resolves to `"orchestrator"` so a stale
/// `"orchestrator"` object in `settings.json` never leaks onto single-model defaults.
pub fn parse_agy_settings_defaults(raw_json: &str, models: &[ModelOption]) -> RuntimeDefaults {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return RuntimeDefaults::default();
    };
    let Some(raw_model) = val
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return RuntimeDefaults::default();
    };

    let mut catalog = collapse_agy_models(models.to_vec());
    if let Some(agy_entry) = builtin_catalog().into_iter().find(|e| e.id == "agy") {
        catalog = merge_agy_models(&catalog, &agy_entry.default_models);
    }

    let Some((resolved_model, resolved_effort)) =
        resolve_agy_model_and_effort(raw_model, &catalog, true)
    else {
        return RuntimeDefaults::default();
    };

    if resolved_model == ORCHESTRATOR_MODEL_ID {
        let mut orch = OrchestratorConfig::default();
        if let Some(orch_obj) = val.get("orchestrator").and_then(Value::as_object) {
            if let Some(raw_planner) = orch_obj
                .get("planner")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some((pm, pe)) = resolve_agy_model_and_effort(raw_planner, &catalog, false)
            {
                orch.planner_model = Some(pm);
                orch.planner_effort = pe;
            }
            if let Some(raw_worker) = orch_obj
                .get("executor")
                .or_else(|| orch_obj.get("worker"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some((wm, we)) = resolve_agy_model_and_effort(raw_worker, &catalog, false)
            {
                orch.worker_model = Some(wm);
                orch.worker_effort = we;
            }
        }
        let orchestrator = orch
            .into_non_empty()
            .or_else(|| legacy_orchestrator_preset_from_label(raw_model));
        return RuntimeDefaults {
            model: Some(ORCHESTRATOR_MODEL_ID.to_owned()),
            effort: None,
            orchestrator,
        };
    }

    RuntimeDefaults {
        model: Some(resolved_model),
        effort: resolved_effort,
        orchestrator: None,
    }
}

/// Strictly read-only host CLI settings adapter for runtime defaults.
///
/// Only `AcpBackendKind::Agy` requires reading host `settings.json`; `Codex` and `Pi`
/// natively honor their own CLI settings during session startup.
pub fn read_cli_runtime_defaults(
    kind: AcpBackendKind,
    app_data_root: Option<&Path>,
    models: &[ModelOption],
) -> RuntimeDefaults {
    match kind {
        AcpBackendKind::Agy => {
            let root = app_data_root
                .map(Path::to_path_buf)
                .or_else(resolve_default_app_data_root);
            let Some(root) = root else {
                return RuntimeDefaults::default();
            };
            let path = root.join("settings.json");
            let Ok(raw) = std::fs::read_to_string(path) else {
                return RuntimeDefaults::default();
            };
            parse_agy_settings_defaults(&raw, models)
        }
        AcpBackendKind::Codex | AcpBackendKind::Pi => RuntimeDefaults::default(),
    }
}
