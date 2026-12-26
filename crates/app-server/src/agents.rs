//! Herdr-backed Agent catalog probing, Onboarding quick setup, Global Identity &
//! Agent management, and Project-level identity backend overrides.
use super::*;
use canban_runtimes::ModelOption;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

pub fn parse_codex_cached_models_json(val: &Value, defaults: &[ModelOption]) -> Vec<ModelOption> {
    let mut out = Vec::new();
    if let Some(models) = val["models"].as_array() {
        for m in models {
            if m["visibility"].as_str() == Some("hide") {
                continue;
            }
            let Some(slug) = m["slug"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let label = m["display_name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(slug);
            let supported_efforts = m["supported_reasoning_levels"].as_array().map(|arr| {
                let mut levels = Vec::new();
                for item in arr {
                    if let Some(eff) = item["effort"]
                        .as_str()
                        .or_else(|| item.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        && !levels.iter().any(|existing: &String| existing == eff)
                    {
                        levels.push(eff.to_owned());
                    }
                }
                levels
            });
            let default_effort = m["default_reasoning_level"]
                .as_str()
                .or_else(|| m["default_reasoning_effort"].as_str())
                .or_else(|| m["defaultReasoningEffort"].as_str())
                .or_else(|| m["default_effort"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if !out.iter().any(|x: &ModelOption| x.id == slug) {
                out.push(ModelOption {
                    id: slug.to_owned(),
                    label: label.to_owned(),
                    supported_efforts,
                    default_effort,
                    effort_labels: BTreeMap::new(),
                });
            }
        }
    }
    if out.is_empty() {
        defaults.to_vec()
    } else {
        out
    }
}

pub(crate) fn probe_codex_cached_models_opt() -> Option<Vec<ModelOption>> {
    let home = std::env::var_os("HOME")?;
    let cache_path = std::path::PathBuf::from(home).join(".codex/models_cache.json");
    let bytes = std::fs::read(&cache_path).ok()?;
    let val = serde_json::from_slice::<Value>(&bytes).ok()?;
    let parsed = parse_codex_cached_models_json(&val, &[]);
    (!parsed.is_empty()).then_some(parsed)
}

fn probe_codex_cached_models(defaults: &[ModelOption]) -> Vec<ModelOption> {
    probe_codex_cached_models_opt().unwrap_or_else(|| defaults.to_vec())
}

pub(super) fn parse_agy_models_output(text: &str) -> Vec<ModelOption> {
    let mut parsed = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Fetching ") {
            continue;
        }
        if let Some((id, label)) = trimmed.split_once('\t') {
            let id = id.trim();
            let label = label.trim();
            if !id.is_empty() && !parsed.iter().any(|m: &ModelOption| m.id == id) {
                parsed.push(ModelOption {
                    id: id.to_owned(),
                    label: if label.is_empty() {
                        id.to_owned()
                    } else {
                        label.to_owned()
                    },
                    supported_efforts: None,
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                });
            }
        }
    }
    canban_runtimes::collapse_agy_models(parsed)
}

pub(super) const AGENT_MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const AGENT_MODEL_CACHE_TTL_MS: u64 = 300_000;

fn validate_profile_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "Agent/Identity ID '{id}' must use 1..64 ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}

fn default_acp_agent_is_valid(runtimes: &[RuntimeConfig], id: &str) -> bool {
    if id.is_empty() || canban_types::is_legacy_role_id(id) {
        return false;
    }
    if let Some(rt) = runtimes.iter().find(|x| x.id == id && !x.is_identity()) {
        return rt.enabled;
    }
    canban_runtimes::AcpBackendKind::parse(id).is_some()
}

fn parse_orchestrator_param(val: &Value) -> Result<Option<canban_types::OrchestratorConfig>> {
    if val.is_null() {
        return Ok(None);
    }
    let parsed: canban_types::OrchestratorConfig =
        serde_json::from_value(val.clone()).context("Invalid orchestrator configuration")?;
    Ok(parsed.into_non_empty())
}

fn profile_supports_orchestrator(profiles: &[RuntimeConfig], prof: &RuntimeConfig) -> bool {
    prof.is_agy()
        || prof.preset.as_deref().is_some_and(|preset| {
            profiles
                .iter()
                .any(|p| p.id == preset && !p.is_identity() && p.is_agy())
        })
}

impl AppServer {
    /// Returns the instance-scoped cache of probed `agy` models for this `AppServer`.
    pub fn probed_agy_models(&self) -> Vec<ModelOption> {
        self.model_probes
            .probed_agy_models
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Invalidates instance-scoped CLI model probe caches so subsequent probes query fresh models.
    pub(crate) fn clear_model_probe_caches(&self) {
        if let Ok(mut guard) = self.model_probes.cache.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.model_probes.probed_agy_models.lock() {
            guard.clear();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_cli_models_with_timeout_and_env(
        &self,
        cache_key: &str,
        program: &str,
        args: &[&str],
        timeout: Duration,
        defaults: &[ModelOption],
        parser: fn(&str) -> Vec<ModelOption>,
        update_agy_cache: bool,
        extra_env: &BTreeMap<String, String>,
        unset_keys: &BTreeSet<String>,
    ) -> Vec<ModelOption> {
        let now_ms = self.now_ms();
        if let Ok(guard) = self.model_probes.cache.lock()
            && let Some((ts, cached)) = guard.get(cache_key)
            && now_ms.saturating_sub(*ts) < AGENT_MODEL_CACHE_TTL_MS
            && !cached.is_empty()
        {
            if update_agy_cache
                && let Ok(mut agy_guard) = self.model_probes.probed_agy_models.lock()
            {
                *agy_guard = cached.clone();
            }
            return cached.clone();
        }

        let program_owned = program.to_owned();
        let args_owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let extra_env_owned = extra_env.clone();
        let unset_keys_owned = unset_keys.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let run_probe = move || {
            let mut cmd = canban_exec::command(&program_owned);
            for key in &unset_keys_owned {
                cmd.env_remove(key);
            }
            if !extra_env_owned.is_empty() {
                cmd.envs(&extra_env_owned);
            }
            cmd.args(&args_owned)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            let parsed = match cmd.output() {
                Ok(output) if output.status.success() => {
                    let text = String::from_utf8_lossy(&output.stdout);
                    parser(&text)
                }
                _ => Vec::new(),
            };
            let _ = tx.send(parsed);
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(run_probe);
        } else {
            std::thread::spawn(run_probe);
        }

        if let Ok(parsed) = rx.recv_timeout(timeout)
            && !parsed.is_empty()
        {
            if update_agy_cache
                && let Ok(mut agy_guard) = self.model_probes.probed_agy_models.lock()
            {
                *agy_guard = parsed.clone();
            }
            if let Ok(mut guard) = self.model_probes.cache.lock() {
                guard.insert(cache_key.to_owned(), (self.now_ms(), parsed.clone()));
            }
            return parsed;
        }

        if update_agy_cache
            && let Ok(agy_guard) = self.model_probes.probed_agy_models.lock()
            && !agy_guard.is_empty()
        {
            return agy_guard.clone();
        }

        defaults.to_vec()
    }

    fn probe_agy_models(
        &self,
        agy_path: &str,
        defaults: &[ModelOption],
        env_fingerprint: &str,
        extra_env: &BTreeMap<String, String>,
        unset_keys: &BTreeSet<String>,
    ) -> Vec<ModelOption> {
        let cache_key = format!("agy:{agy_path}:{env_fingerprint}");
        self.probe_cli_models_with_timeout_and_env(
            &cache_key,
            agy_path,
            &["models"],
            AGENT_MODEL_PROBE_TIMEOUT,
            defaults,
            parse_agy_models_output,
            true,
            extra_env,
            unset_keys,
        )
    }

    fn models_for_entry(
        &self,
        entry: &canban_runtimes::CatalogEntry,
        installed_path: Option<&str>,
        env_fingerprint: &str,
        extra_env: &BTreeMap<String, String>,
        unset_keys: &BTreeSet<String>,
    ) -> Vec<ModelOption> {
        match entry.id.as_str() {
            "agy" => {
                if let Some(path) = installed_path {
                    return self.probe_agy_models(
                        path,
                        &entry.default_models,
                        env_fingerprint,
                        extra_env,
                        unset_keys,
                    );
                }
            }
            "codex" => {
                return probe_codex_cached_models(&entry.default_models);
            }
            _ => {}
        }
        entry.default_models.clone()
    }

    fn probe_models_for_profile(
        &self,
        entry: &canban_runtimes::CatalogEntry,
        installed_path: Option<&str>,
        profile: Option<&RuntimeConfig>,
    ) -> Vec<ModelOption> {
        if !self.platform.exec_runner.is_system() {
            return entry.default_models.clone();
        }
        let resolved_probe_env = self
            .resolve_runtime_env(profile, None, &BTreeMap::new(), None, Some("local"))
            .ok();
        let empty_map = BTreeMap::new();
        let empty_set = BTreeSet::new();
        let (probe_fp, probe_env, probe_unset) = match resolved_probe_env.as_ref() {
            Some(r) => (r.fingerprint.as_str(), &r.env, &r.unset_keys),
            None => ("", &empty_map, &empty_set),
        };
        self.models_for_entry(entry, installed_path, probe_fp, probe_env, probe_unset)
    }

    pub(super) fn agent_catalog(&self, p: Value) -> Result<Value> {
        let force_refresh = p
            .get("force_refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if force_refresh {
            self.clear_model_probe_caches();
        }
        let config = self.config();
        let catalog = canban_runtimes::builtin_catalog();
        let mut bins: Vec<&str> = catalog.iter().map(|e| e.binary.as_str()).collect();
        for prof in &config.runtimes {
            if !prof.is_identity()
                && let Some(cmd) = prof.command().first()
                && !bins.contains(&cmd.as_str())
            {
                bins.push(cmd.as_str());
            }
        }
        if self.platform.exec_runner.is_system() {
            let max_age = if force_refresh {
                Duration::ZERO
            } else {
                Duration::from_secs(2)
            };
            canban_pty::refresh_local_shell_path_if_stale(max_age);
        }
        let host =
            canban_pty::host::Host::with_runner(config.clone(), self.platform.exec_runner.clone());
        let (probed, probe_error) = match host.probe_binaries(&bins) {
            Ok(map) => (map, None),
            Err(e) => (BTreeMap::new(), Some(format!("{e:#}"))),
        };

        let herdr_templates = self
            .herdr_client_with_config(config.clone())
            .call("templates.list", json!({}))
            .ok()
            .and_then(|v| {
                v["templates"]
                    .as_array()
                    .cloned()
                    .or_else(|| v.as_array().cloned())
            })
            .unwrap_or_default();

        let presets = canban_runtimes::presets(&self.home).unwrap_or_default();
        let builtin_ids: BTreeSet<String> = catalog.iter().map(|e| e.id.clone()).collect();
        let raw_config = self
            .load_unmigrated_config()
            .unwrap_or_else(|_| config.clone());

        let mut agents = Vec::new();
        for entry in &catalog {
            let existing = config
                .runtimes
                .iter()
                .find(|prof| prof.id == entry.id && !prof.is_identity());
            let effective_bin = existing
                .and_then(|p| p.command().first().map(String::as_str))
                .unwrap_or(entry.binary.as_str());
            let installed_path = probed
                .get(effective_bin)
                .or_else(|| probed.get(&entry.binary))
                .cloned();
            let probe_for_models = probed
                .get(effective_bin)
                .or_else(|| probed.get(&entry.binary))
                .map(String::as_str);
            let models = self.probe_models_for_profile(entry, probe_for_models, existing);
            agents.push(json!({
                "id": entry.id,
                "display_name": existing.and_then(|p| p.name.clone()).unwrap_or_else(|| entry.display_name.clone()),
                "binary": effective_bin,
                "default_argv": entry.argv,
                "kind": "builtin",
                "resumable": entry.resumable,
                "installed": probed.contains_key(effective_bin),
                "path": installed_path,
                "configured": existing.is_some(),
                "enabled": existing.is_some_and(|p| p.enabled),
                "models": models,
                "supported_efforts": entry.supported_efforts,
                "supports_model": !entry.model_args.is_empty(),
                "supports_effort": !entry.effort_args.is_empty(),
                "supports_orchestrator": entry.supports_orchestrator,
            }));
        }

        // User-defined preset files (`config/presets/*.json`) not in builtin 24
        for (preset_id, preset_prof) in &presets {
            if builtin_ids.contains(preset_id) {
                continue;
            }
            let existing = config
                .runtimes
                .iter()
                .find(|prof| prof.id == *preset_id && !prof.is_identity());
            let bin = existing
                .and_then(|p| p.command().first().cloned())
                .or_else(|| preset_prof.command().first().cloned())
                .unwrap_or_else(|| preset_id.clone());
            let installed_path = probed.get(&bin).cloned();
            let meta = canban_runtimes::catalog_entry_for_runtime(preset_prof);
            let models = meta
                .as_ref()
                .map(|m| self.probe_models_for_profile(m, installed_path.as_deref(), existing))
                .unwrap_or_default();
            let supported_efforts = meta
                .as_ref()
                .map(|m| m.supported_efforts.clone())
                .unwrap_or_default();
            let supports_effort = meta.as_ref().is_some_and(|m| !m.effort_args.is_empty())
                || existing
                    .unwrap_or(preset_prof)
                    .command()
                    .iter()
                    .any(|a| a.contains("{effort}"));
            let supports_orchestrator = meta.as_ref().is_some_and(|m| m.supports_orchestrator);
            agents.push(json!({
                "id": preset_id,
                "display_name": existing
                    .and_then(|p| p.name.clone())
                    .or_else(|| preset_prof.name.clone())
                    .unwrap_or_else(|| preset_id.clone()),
                "binary": bin,
                "default_argv": preset_prof.command(),
                "kind": "preset",
                "resumable": !existing.unwrap_or(preset_prof).resume_command().is_empty(),
                "installed": installed_path.is_some(),
                "path": installed_path,
                "configured": existing.is_some(),
                "enabled": existing.is_some_and(|p| p.enabled),
                "models": models,
                "supported_efforts": supported_efforts,
                "supports_model": true,
                "supports_effort": supports_effort,
                "supports_orchestrator": supports_orchestrator,
            }));
        }

        // Custom CLI direct profiles in `agents.json`
        for prof in &config.runtimes {
            if prof.is_identity()
                || builtin_ids.contains(&prof.id)
                || presets.contains_key(&prof.id)
            {
                continue;
            }
            let bin = prof
                .command()
                .first()
                .cloned()
                .unwrap_or_else(|| prof.id.clone());
            let is_herdr_tpl = prof
                .preset
                .as_deref()
                .is_some_and(|s| s.starts_with("herdr:"));
            let installed_path = if is_herdr_tpl {
                Some(format!("herdr template ({bin})"))
            } else {
                probed.get(&bin).cloned()
            };
            let meta = canban_runtimes::catalog_entry_for_runtime(prof);
            let models = meta
                .as_ref()
                .map(|m| self.probe_models_for_profile(m, installed_path.as_deref(), Some(prof)))
                .unwrap_or_default();
            let supported_efforts = meta
                .as_ref()
                .map(|m| m.supported_efforts.clone())
                .unwrap_or_default();
            let supports_effort = !is_herdr_tpl
                && (meta.as_ref().is_some_and(|m| !m.effort_args.is_empty())
                    || prof.command().iter().any(|a| a.contains("{effort}")));
            let supports_orchestrator =
                !is_herdr_tpl && meta.as_ref().is_some_and(|m| m.supports_orchestrator);
            let default_argv = if let Some(tpl) = prof
                .preset
                .as_deref()
                .and_then(|s| s.strip_prefix("herdr:"))
            {
                vec![tpl.to_owned(), "{prompt}".into()]
            } else if let Some(pn) = prof.preset.as_deref()
                && let Some(pp) = presets.get(pn)
            {
                pp.command().to_vec()
            } else {
                Vec::new()
            };
            agents.push(json!({
                "id": prof.id,
                "display_name": prof.name.clone().unwrap_or_else(|| prof.id.clone()),
                "binary": bin,
                "default_argv": default_argv,
                "kind": if is_herdr_tpl { "herdr_template" } else { "custom" },
                "resumable": !prof.resume_command().is_empty(),
                "installed": installed_path.is_some(),
                "path": installed_path,
                "configured": true,
                "enabled": prof.enabled,
                "models": models,
                "supported_efforts": supported_efforts,
                "supports_model": !is_herdr_tpl,
                "supports_effort": supports_effort,
                "supports_orchestrator": supports_orchestrator,
            }));
        }

        Ok(json!({
            "probe_error": probe_error,
            "agents": agents,
            "herdr_templates": herdr_templates,
            "config": config,
            "raw_profiles": raw_config.runtimes,
        }))
    }

    fn save_raw_config(&self, mut raw: Config) -> Result<Config> {
        let resolved = canban_runtimes::resolve_with_runner(
            raw.clone(),
            &self.home,
            self.platform.exec_runner.as_ref(),
        )?;
        Self::validate_config(&resolved)?;
        self.validate_references(&resolved)?;
        // Persist concise `raw` JSON while publishing resolved in-memory `Config`.
        for prof in &mut raw.runtimes {
            if prof.preset.is_some()
                && prof.is_identity()
                && prof.argv.is_none()
                && prof.resume_argv.is_none()
            {
                prof.exit = None;
                prof.session_instruction = None;
            }
        }
        let path = self.home.join("config/agents.json");
        canban_context::atomic_with_durability(
            &path,
            &serde_json::to_vec_pretty(&raw)?,
            self.platform.fs_durability,
        )?;
        *self.config.write().unwrap() = resolved.clone();
        self.emit("configuration", None);
        self.emit("acp_runtimes", None);
        self.utilities.usage.on_config_changed(resolved.clone());
        Ok(resolved)
    }

    pub(super) fn load_unmigrated_config(&self) -> Result<Config> {
        let path = self.home.join("config/agents.json");
        let bytes = std::fs::read(&path)?;
        let mut value: Value = serde_json::from_slice(&bytes)?;
        let _ = canban_runtimes::migrate(&mut value)?;
        Ok(serde_json::from_value(value)?)
    }

    /// Onboarding / Re-run Agent Setup wizard (`agent.setup`).
    /// Atomically updates enabled direct runtimes, persists `default_acp_agent` /
    /// `default_agent`, strips legacy built-in role identities, and marks `onboarded = true`.
    pub(super) fn agent_setup(&self, p: Value) -> Result<Value> {
        let mut raw = self.load_unmigrated_config()?;
        let enabled_ids: BTreeSet<String> = strings(&p, "enabled_agents").into_iter().collect();
        ensure!(
            !enabled_ids.is_empty(),
            "Select at least one enabled runtime to continue"
        );
        let default_engine = p["default_engine"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| enabled_ids.iter().next().cloned().unwrap());
        ensure!(
            enabled_ids.contains(&default_engine),
            "Primary runtime '{default_engine}' must be enabled"
        );
        ensure!(
            !canban_types::is_legacy_role_id(&default_engine),
            "Legacy role identity '{default_engine}' is no longer supported; select a runtime"
        );

        // Strip legacy role identities and update existing direct runtimes' `enabled` flag.
        raw.runtimes.retain(|prof| !prof.is_identity());
        for prof in &mut raw.runtimes {
            prof.enabled = enabled_ids.contains(&prof.id);
        }

        // Ensure every newly enabled runtime exists in `raw.runtimes`.
        let catalog = canban_runtimes::builtin_catalog();
        let presets = canban_runtimes::presets(&self.home).unwrap_or_default();
        for agent_id in &enabled_ids {
            validate_profile_id(agent_id)?;
            ensure!(
                !canban_types::is_legacy_role_id(agent_id),
                "Legacy role identity '{agent_id}' is no longer supported; select a runtime"
            );
            if let Some(existing) = raw
                .runtimes
                .iter_mut()
                .find(|prof| prof.id == *agent_id && !prof.is_identity())
            {
                existing.enabled = true;
                continue;
            }
            if let Some(entry) = catalog.iter().find(|e| e.id == *agent_id) {
                raw.runtimes.push(RuntimeConfig {
                    id: entry.id.clone(),
                    name: Some(entry.display_name.clone()),
                    enabled: true,
                    identity: false,
                    preset: Some(entry.id.clone()),
                    ..Default::default()
                });
            } else if presets.contains_key(agent_id) {
                raw.runtimes.push(RuntimeConfig {
                    id: agent_id.clone(),
                    enabled: true,
                    identity: false,
                    preset: Some(agent_id.clone()),
                    ..Default::default()
                });
            } else if let Some(tpl) = agent_id.strip_prefix("herdr-") {
                raw.runtimes
                    .push(canban_runtimes::herdr_template_runtime(tpl));
            } else {
                bail!("Unknown runtime '{agent_id}'");
            }
        }

        let chosen_default = if let Some(explicit_def) = p["default_agent"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ensure!(
                !canban_types::is_legacy_role_id(explicit_def),
                "Legacy role identity '{explicit_def}' is no longer supported; select a runtime"
            );
            explicit_def.to_owned()
        } else {
            default_engine.clone()
        };
        raw.default_acp_agent = Some(chosen_default.clone());
        raw.default_agent = chosen_default;
        raw.onboarded = true;

        let resolved = self.save_raw_config(raw)?;
        Ok(serde_json::to_value(resolved)?)
    }

    /// Fine-grained Global Runtime mutations (`config.agents.save`).
    pub(super) fn save_agents_config(&self, p: Value) -> Result<Value> {
        let mut raw = self.load_unmigrated_config()?;
        let op = p["op"].as_str().unwrap_or("save");
        match op {
            "set_terminal_env_mode" => {
                let raw_mode = strp(&p, "terminal_env_mode")?.trim();
                let mode = HostTerminalEnvMode::parse(raw_mode)
                    .with_context(|| format!("Invalid terminal_env_mode '{raw_mode}'"))?;
                raw.terminal_env_mode = mode;
            }
            "set_default" => {
                let target = strp(&p, "default_agent")?.trim().trim_start_matches('@');
                ensure!(
                    !canban_types::is_legacy_role_id(target),
                    "Legacy role identity '{target}' is no longer supported; pick a runtime"
                );
                let prof = raw
                    .runtimes
                    .iter()
                    .find(|x| x.id == target && !x.is_identity())
                    .with_context(|| format!("Unknown runtime '{target}'"))?;
                ensure!(
                    prof.enabled,
                    "Enable '{target}' before setting it as default"
                );
                raw.default_acp_agent = Some(target.to_owned());
                raw.default_agent = target.to_owned();
            }
            "toggle_agent" => {
                let target = strp(&p, "id")?.trim();
                validate_profile_id(target)?;
                let enabled = p["enabled"].as_bool().unwrap_or(true);
                if let Some(existing) = raw
                    .runtimes
                    .iter_mut()
                    .find(|x| x.id == target && !x.is_identity())
                {
                    existing.enabled = enabled;
                } else if enabled {
                    let catalog = canban_runtimes::builtin_catalog();
                    let presets = canban_runtimes::presets(&self.home).unwrap_or_default();
                    if let Some(entry) = catalog.iter().find(|e| e.id == target) {
                        raw.runtimes.push(RuntimeConfig {
                            id: entry.id.clone(),
                            name: Some(entry.display_name.clone()),
                            enabled: true,
                            identity: false,
                            preset: Some(entry.id.clone()),
                            ..Default::default()
                        });
                    } else if presets.contains_key(target) {
                        raw.runtimes.push(RuntimeConfig {
                            id: target.to_owned(),
                            enabled: true,
                            identity: false,
                            preset: Some(target.to_owned()),
                            ..Default::default()
                        });
                    } else if let Some(tpl) = target.strip_prefix("herdr-") {
                        raw.runtimes
                            .push(canban_runtimes::herdr_template_runtime(tpl));
                    } else {
                        bail!("Unknown runtime '{target}'");
                    }
                }
                let default_valid = raw
                    .runtimes
                    .iter()
                    .any(|x| x.id == raw.default_agent && x.enabled && !x.is_identity());
                let acp_valid = raw
                    .default_acp_agent
                    .as_deref()
                    .is_some_and(|id| default_acp_agent_is_valid(&raw.runtimes, id));
                if !default_valid || !acp_valid {
                    if let Some(fallback) =
                        raw.runtimes.iter().find(|x| x.enabled && !x.is_identity())
                    {
                        if !default_valid {
                            raw.default_agent = fallback.id.clone();
                        }
                        if !acp_valid {
                            raw.default_acp_agent = Some(fallback.id.clone());
                        }
                    } else {
                        if !default_valid {
                            raw.default_agent.clear();
                        }
                        if !acp_valid {
                            raw.default_acp_agent = None;
                        }
                    }
                }
            }
            "upsert_custom_agent" => {
                let id = strp(&p, "id")?.trim();
                validate_profile_id(id)?;
                ensure!(
                    !canban_types::is_legacy_role_id(id),
                    "Legacy role identity '{id}' is no longer supported; choose another runtime ID"
                );
                let argv = strings(&p, "argv");
                let template = p["herdr_template"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let (preset, final_argv) = if let Some(tpl) = template {
                    (
                        Some(format!("herdr:{tpl}")),
                        Some(vec![tpl.to_owned(), "{prompt}".into()]),
                    )
                } else {
                    ensure!(!argv.is_empty(), "Launch command (argv) is required");
                    (None, Some(argv))
                };
                let resume_argv = strings(&p, "resume_argv");
                let display = p["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let existing_opts = raw
                    .runtimes
                    .iter()
                    .find(|x| x.id == id)
                    .map(|x| (x.model.clone(), x.effort.clone(), x.orchestrator.clone()));
                let next_model = if p.get("model").is_some() {
                    p["model"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                } else {
                    existing_opts.as_ref().and_then(|(m, _, _)| m.clone())
                };
                let next_effort = if p.get("effort").is_some() {
                    p["effort"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                } else {
                    existing_opts.as_ref().and_then(|(_, e, _)| e.clone())
                };
                let parsed_orch = p
                    .get("orchestrator")
                    .map(parse_orchestrator_param)
                    .transpose()?;
                let next_orch = parsed_orch
                    .clone()
                    .unwrap_or_else(|| existing_opts.and_then(|(_, _, o)| o));
                let mut new_prof = RuntimeConfig {
                    id: id.to_owned(),
                    name: display,
                    enabled: p["enabled"].as_bool().unwrap_or(true),
                    identity: false,
                    preset,
                    model: next_model,
                    effort: next_effort,
                    orchestrator: next_orch,
                    role_instruction: String::new(),
                    argv: final_argv,
                    resume_argv: (!resume_argv.is_empty()).then_some(resume_argv),
                    exit: Some(ExitAction::Manual),
                    session_instruction: None,
                };
                if new_prof.is_agy() {
                    if let Some(m) = new_prof.model.as_deref()
                        && canban_types::is_orchestrator_model_id(m)
                    {
                        if let Some(legacy) = canban_types::legacy_agy_orchestrator_preset(m)
                            && parsed_orch.is_none()
                            && new_prof.orchestrator.is_none()
                        {
                            new_prof.orchestrator = Some(legacy);
                        }
                        new_prof.model = Some(canban_types::ORCHESTRATOR_MODEL_ID.to_owned());
                        new_prof.effort = None;
                    } else if parsed_orch.as_ref().is_some_and(Option::is_some) {
                        new_prof.model = Some(canban_types::ORCHESTRATOR_MODEL_ID.to_owned());
                        new_prof.effort = None;
                    } else {
                        new_prof.orchestrator = None;
                    }
                } else {
                    if new_prof
                        .model
                        .as_deref()
                        .is_some_and(canban_types::is_orchestrator_model_id)
                        || parsed_orch.as_ref().is_some_and(Option::is_some)
                    {
                        bail!("Orchestrator mode is only supported by Antigravity (agy)");
                    }
                    new_prof.orchestrator = None;
                }
                if let Some(existing) = raw.runtimes.iter_mut().find(|x| x.id == id) {
                    *existing = new_prof;
                } else {
                    raw.runtimes.push(new_prof);
                }
            }
            "set_profile_options" => {
                let id = strp(&p, "id")?.trim().trim_start_matches('@');
                validate_profile_id(id)?;
                let catalog = canban_runtimes::builtin_catalog();
                let presets = canban_runtimes::presets(&self.home).unwrap_or_default();
                if !raw.runtimes.iter().any(|x| x.id == id) {
                    if let Some(entry) = catalog.iter().find(|e| e.id == id) {
                        raw.runtimes.push(RuntimeConfig {
                            id: entry.id.clone(),
                            name: Some(entry.display_name.clone()),
                            enabled: true,
                            identity: false,
                            preset: Some(entry.id.clone()),
                            ..Default::default()
                        });
                    } else if presets.contains_key(id) {
                        raw.runtimes.push(RuntimeConfig {
                            id: id.to_owned(),
                            enabled: true,
                            identity: false,
                            preset: Some(id.to_owned()),
                            ..Default::default()
                        });
                    } else {
                        bail!("Unknown runtime '{id}'");
                    }
                }
                let supports_orch = raw
                    .runtimes
                    .iter()
                    .find(|x| x.id == id)
                    .is_some_and(|x| profile_supports_orchestrator(&raw.runtimes, x));
                let parsed_orch_param = p
                    .get("orchestrator")
                    .map(parse_orchestrator_param)
                    .transpose()?;
                let prof = raw
                    .runtimes
                    .iter_mut()
                    .find(|x| x.id == id)
                    .with_context(|| format!("Unknown runtime '{id}'"))?;
                if p.get("model").is_some() {
                    let next_model = p["model"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if let Some(m) = next_model.as_deref()
                        && canban_types::is_orchestrator_model_id(m)
                    {
                        ensure!(
                            supports_orch,
                            "Orchestrator mode is only supported by Antigravity (agy)"
                        );
                        if let Some(legacy) = canban_types::legacy_agy_orchestrator_preset(m)
                            && parsed_orch_param.is_none()
                            && prof.orchestrator.is_none()
                        {
                            prof.orchestrator = Some(legacy);
                        }
                        prof.model = Some(canban_types::ORCHESTRATOR_MODEL_ID.to_owned());
                        prof.effort = None;
                    } else {
                        prof.model = next_model;
                        if parsed_orch_param.is_none() {
                            prof.orchestrator = None;
                        }
                    }
                }
                if p.get("effort").is_some() {
                    if prof
                        .model
                        .as_deref()
                        .is_some_and(canban_types::is_orchestrator_model_id)
                    {
                        prof.effort = None;
                    } else {
                        prof.effort = p["effort"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                }
                if let Some(opt_orch) = parsed_orch_param {
                    match opt_orch {
                        Some(orch) => {
                            ensure!(
                                supports_orch,
                                "Orchestrator mode is only supported by Antigravity (agy)"
                            );
                            if !prof.is_identity() && prof.model.is_none() {
                                prof.model = Some(canban_types::ORCHESTRATOR_MODEL_ID.to_owned());
                            }
                            prof.orchestrator = Some(orch);
                            prof.effort = None;
                        }
                        None => {
                            prof.orchestrator = None;
                        }
                    }
                }
                if let Some(argv_val) = p.get("argv") {
                    let preset_default_argv: Option<Vec<String>> =
                        prof.preset.as_deref().and_then(|pn| {
                            if let Some(tpl) = pn.strip_prefix("herdr:") {
                                Some(vec![tpl.to_owned(), "{prompt}".into()])
                            } else {
                                presets.get(pn).and_then(|pp| pp.argv.clone())
                            }
                        });
                    if argv_val.is_null() {
                        ensure!(
                            preset_default_argv.is_some(),
                            "Custom CLI runtime '{id}' has no preset default command to reset to"
                        );
                        prof.argv = None;
                    } else {
                        let parsed = strings(&p, "argv");
                        ensure!(
                            !parsed.is_empty() && !parsed[0].trim().is_empty(),
                            "Command cannot be empty"
                        );
                        let mut cleaned = parsed;
                        cleaned[0] = cleaned[0].trim().to_owned();
                        if preset_default_argv.as_ref() == Some(&cleaned) {
                            prof.argv = None;
                        } else {
                            prof.argv = Some(cleaned);
                        }
                    }
                }
            }
            "upsert_identity" => {
                bail!("Role identities are no longer supported; create a Bot instead");
            }
            "delete_profile" => {
                let id = strp(&p, "id")?.trim();
                let before = raw.runtimes.len();
                raw.runtimes.retain(|x| x.id != id);
                ensure!(raw.runtimes.len() < before, "Runtime '{id}' not found");
                {
                    let mut store = self.store.lock().unwrap();
                    store.write(|db| {
                        canban_storage::env::delete_scope(
                            db.conn,
                            canban_storage::env::SCOPE_AGENT,
                            id,
                        )
                    })?;
                }
                let fallback_id = raw
                    .runtimes
                    .iter()
                    .find(|x| x.enabled && !x.is_identity())
                    .map(|x| x.id.clone());
                if raw.default_agent == id {
                    raw.default_agent = fallback_id.clone().unwrap_or_default();
                }
                if raw.default_acp_agent.as_deref() == Some(id) {
                    raw.default_acp_agent = fallback_id;
                }
            }
            "replace_profiles" => {
                let incoming: Vec<RuntimeConfig> = serde_json::from_value(p["profiles"].clone())
                    .context("Invalid profiles list")?;
                let filtered: Vec<RuntimeConfig> = incoming
                    .into_iter()
                    .filter(|prof| !prof.is_identity())
                    .collect();
                ensure!(!filtered.is_empty(), "At least one runtime is required");
                for prof in &filtered {
                    validate_profile_id(&prof.id)?;
                }
                raw.runtimes = filtered;
                let fallback_id = raw
                    .runtimes
                    .iter()
                    .find(|x| x.enabled)
                    .map(|x| x.id.clone());
                if let Some(def) = p["default_agent"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
                    && raw.runtimes.iter().any(|x| x.id == def && x.enabled)
                {
                    raw.default_agent = def.to_owned();
                    raw.default_acp_agent = Some(def.to_owned());
                } else {
                    if !raw
                        .runtimes
                        .iter()
                        .any(|x| x.id == raw.default_agent && x.enabled)
                    {
                        raw.default_agent = fallback_id.clone().unwrap_or_default();
                    }
                    if !raw
                        .default_acp_agent
                        .as_deref()
                        .is_some_and(|id| default_acp_agent_is_valid(&raw.runtimes, id))
                    {
                        raw.default_acp_agent = fallback_id;
                    }
                }
            }
            _ => bail!("Unsupported config.agents.save op: {op}"),
        }
        let resolved = self.save_raw_config(raw)?;
        Ok(serde_json::to_value(resolved)?)
    }

    pub(super) fn parse_agent_overrides(
        &self,
        config: &Config,
        value: Option<&Value>,
    ) -> Result<BTreeMap<String, ProjectAgentOverride>> {
        let mut overrides = BTreeMap::new();
        let Some(obj) = value.and_then(Value::as_object) else {
            return Ok(overrides);
        };
        for (role_id, target_val) in obj {
            let role_id = role_id.trim();
            if target_val.is_null() {
                continue;
            }
            let mut parsed: ProjectAgentOverride = if let Some(s) = target_val.as_str() {
                ProjectAgentOverride::from_agent(s).normalized()
            } else if target_val.is_object() {
                serde_json::from_value(target_val.clone())
                    .with_context(|| format!("Invalid Project override for '{role_id}'"))?
            } else {
                bail!("Invalid Project override value for '{role_id}'");
            };
            if parsed.is_empty() {
                continue;
            }
            let role_prof = config
                .runtimes
                .iter()
                .find(|p| p.id == role_id)
                .with_context(|| format!("Unknown runtime '{role_id}'"))?;
            ensure!(
                role_prof.is_identity(),
                "Project overrides are no longer supported for direct runtime '{role_id}'"
            );
            let effective_is_agy = if let Some(target) = parsed.agent.as_deref() {
                let resolved_eng =
                    canban_runtimes::resolve_engine(config, target, Some(&self.home))?;
                if let Some(direct) = config
                    .runtimes
                    .iter()
                    .find(|p| p.id == target && !p.is_identity())
                {
                    ensure!(
                        direct.enabled,
                        "Agent '{target}' is disabled globally; enable it in Settings first"
                    );
                }
                resolved_eng.is_agy()
            } else {
                role_prof.is_agy()
            };
            if parsed
                .model
                .as_deref()
                .is_some_and(canban_types::is_orchestrator_model_id)
                || parsed.orchestrator.is_some()
            {
                ensure!(
                    effective_is_agy,
                    "Orchestrator mode is only supported by Antigravity (agy)"
                );
            }
            if effective_is_agy
                && let Some(m) = parsed.model.as_deref()
                && canban_types::is_orchestrator_model_id(m)
            {
                if let Some(legacy) = canban_types::legacy_agy_orchestrator_preset(m)
                    && parsed.orchestrator.is_none()
                {
                    parsed.orchestrator = Some(legacy);
                }
                parsed.model = Some(canban_types::ORCHESTRATOR_MODEL_ID.to_owned());
                parsed.effort = None;
            }
            overrides.insert(role_id.to_owned(), parsed);
        }
        Ok(overrides)
    }

    /// Save Project-level identity -> Agent overrides (`project.agents`).
    pub(super) fn update_project_agents(&self, p: Value) -> Result<Value> {
        let config = self.config();
        let overrides = self.parse_agent_overrides(&config, p.get("agent_overrides"))?;
        self.mutate("project.agents", &p, |db| {
            let pid = super::resolve_project_id(db, strp(&p, "project_id")?)?;
            let mut project: Project = db.get(&pid)?;
            project.agent_overrides = overrides;
            db.save(&project)?;
            Ok(serde_json::to_value(project)?)
        })
    }
}

#[cfg(test)]
mod model_probe_tests {
    use super::*;

    #[test]
    fn static_agy_defaults_include_neon_and_codex_cache_overrides_removed_defaults() {
        let agy_defaults = canban_runtimes::builtin_catalog()
            .into_iter()
            .find(|e| e.id == "agy")
            .unwrap()
            .default_models;
        let neon = agy_defaults
            .iter()
            .find(|m| m.id == "gemini-4-neon")
            .expect("static agy defaults should include gemini-4-neon");
        assert_eq!(neon.label, "Gemini Neon");
        assert_eq!(
            neon.supported_efforts,
            Some(vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into()
            ])
        );
        let orch = agy_defaults
            .iter()
            .find(|m| m.id == "orchestrator")
            .expect("static agy defaults should include unified orchestrator");
        assert_eq!(orch.supported_efforts, Some(Vec::new()));

        let codex_defaults = vec![
            ModelOption {
                id: "retired-old-model".into(),
                label: "Retired".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
            ModelOption {
                id: "still-here".into(),
                label: "Still Here".into(),
                supported_efforts: None,
                default_effort: None,
                effort_labels: BTreeMap::new(),
            },
        ];
        let parsed = parse_codex_cached_models_json(
            &json!({
                "models": [
                    { "slug": "still-here", "display_name": "Still Here" },
                    { "slug": "brand-new-model", "display_name": "Brand New" }
                ]
            }),
            &codex_defaults,
        );
        let ids: Vec<&str> = parsed.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["still-here", "brand-new-model"]);

        // Empty live cache still falls back to defaults.
        let fallback = parse_codex_cached_models_json(&json!({ "models": [] }), &codex_defaults);
        assert_eq!(fallback, codex_defaults);
    }
}
