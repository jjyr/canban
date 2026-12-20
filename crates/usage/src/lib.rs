//! Local subscription quota readings. Never returns or persists credentials.
use canban_exec::CommandRunner;
pub use canban_types::is_usage_provider_enabled;
use canban_types::{Clock, Config};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

const PROBE: &str = include_str!("probe.py");
const USAGE_PROVIDERS: [&str; 3] = ["codex", "claude", "agy"];
const AGY_USAGE_TIMEOUT: Duration = Duration::from_secs(20);
const MIN_REQUEST_SPACING_MS: u64 = 10_000;
const REFRESH_INTERVAL_MS: u64 = 600_000;
const REJECTED_BACKOFF_MS: u64 = 1_800_000;
const ERROR_BACKOFF_MS: u64 = 300_000;

type UsageUpdateHook = Arc<dyn Fn(Value) + Send + Sync>;

fn enabled_providers(config: &Config) -> [bool; 3] {
    USAGE_PROVIDERS.map(|p| is_usage_provider_enabled(&config.runtimes, p))
}

fn provider_index(provider: &str) -> Option<usize> {
    match provider {
        "codex" => Some(0),
        "claude" => Some(1),
        "agy" => Some(2),
        _ => None,
    }
}

fn is_provider_in_mask(mask: [bool; 3], provider: &str) -> bool {
    provider_index(provider).is_some_and(|idx| mask[idx])
}

fn has_newly_enabled_provider(previous: Option<[bool; 3]>, current: [bool; 3]) -> bool {
    previous.is_some_and(|prev| (0..3).any(|idx| !prev[idx] && current[idx]))
}

#[derive(Default)]
struct Entry {
    readings: Vec<Value>,
    error: Option<String>,
    busy: bool,
    access_blocked: bool,
    updated: Option<u64>,
    due_ms: Option<u64>,
    requested_ms: Option<u64>,
    last_enabled: Option<[bool; 3]>,
    pending_refresh: Option<Config>,
    on_update: Option<UsageUpdateHook>,
}

impl Entry {
    fn payload(&self) -> Value {
        json!({
            "readings": self.readings,
            "busy": self.busy,
            "updated_at": self.updated,
            "error": self.error,
        })
    }

    fn prune_disabled(&mut self, enabled: [bool; 3], now_ms: u64) -> bool {
        let before = self.readings.len();
        self.readings.retain(|r| {
            r["provider"]
                .as_str()
                .is_some_and(|p| is_provider_in_mask(enabled, p))
        });
        let mut changed = self.readings.len() != before;
        let any_enabled = enabled.iter().any(|&v| v);
        if !any_enabled {
            if self.error.take().is_some() {
                changed = true;
            }
            self.access_blocked = false;
            self.due_ms = None;
        }
        if changed {
            self.updated = Some(
                self.updated
                    .map_or(now_ms, |prev| prev.saturating_add(1).max(now_ms)),
            );
        }
        changed
    }
}

#[derive(Clone)]
pub struct Service {
    entry: Arc<Mutex<Entry>>,
    /// Serializes `on_update` hook delivery in exact state-mutation order without holding
    /// `entry` while executing the callback. Always acquired OUTSIDE `entry.lock()`.
    publish_lock: Arc<Mutex<()>>,
    clock: Arc<dyn Clock>,
    runner: Arc<dyn CommandRunner>,
}

impl Default for Service {
    fn default() -> Self {
        Self::with_deps(canban_types::system_clock(), canban_exec::system_runner())
    }
}

impl Service {
    pub fn with_deps(clock: Arc<dyn Clock>, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            entry: Arc::new(Mutex::new(Entry::default())),
            publish_lock: Arc::new(Mutex::new(())),
            clock,
            runner,
        }
    }

    pub fn set_on_update(&self, hook: impl Fn(Value) + Send + Sync + 'static) {
        self.entry.lock().unwrap().on_update = Some(Arc::new(hook));
    }

    /// Seeds the initial enabled-provider mask at startup without triggering probes.
    pub fn sync_initial_config(&self, config: &Config) {
        let mut e = self.entry.lock().unwrap();
        if e.last_enabled.is_none() {
            e.last_enabled = Some(enabled_providers(config));
        }
    }

    /// Immediately reconciles cached readings when runtime configuration changes:
    /// prunes disabled providers (publishing an update) and bypasses cooldown/spacing to probe
    /// promptly whenever any provider transitions from disabled to enabled.
    pub fn on_config_changed(&self, config: Config) {
        let enabled = enabled_providers(&config);
        let any_enabled = enabled.iter().any(|&v| v);

        let should_run = {
            let _pub_guard = self.publish_lock.lock().unwrap();
            let now_ms = self.clock.now_ms();
            let (pruned_publish, should_run) = {
                let mut e = self.entry.lock().unwrap();
                let newly_enabled = has_newly_enabled_provider(e.last_enabled, enabled);
                e.last_enabled = Some(enabled);
                let pruned = e.prune_disabled(enabled, now_ms);

                if !any_enabled {
                    e.pending_refresh = None;
                    let publish = pruned.then(|| (e.on_update.clone(), e.payload()));
                    (publish, false)
                } else if newly_enabled {
                    e.due_ms = None;
                    e.access_blocked = false;
                    if e.busy {
                        e.pending_refresh = Some(config.clone());
                        let publish = pruned.then(|| (e.on_update.clone(), e.payload()));
                        (publish, false)
                    } else {
                        let publish = (pruned && self.runner.is_system())
                            .then(|| (e.on_update.clone(), e.payload()));
                        e.busy = true;
                        e.requested_ms = Some(now_ms);
                        (publish, true)
                    }
                } else {
                    if e.busy && e.pending_refresh.is_some() {
                        e.pending_refresh = Some(config.clone());
                    }
                    let publish = pruned.then(|| (e.on_update.clone(), e.payload()));
                    (publish, false)
                }
            };
            if let Some((Some(hook), payload)) = pruned_publish {
                hook(payload);
            }
            should_run
        };

        if should_run {
            self.dispatch_probe(config);
        }
    }

    pub fn request(&self, config: Config, refresh: bool) -> Value {
        let enabled = enabled_providers(&config);
        let any_enabled = enabled.iter().any(|&v| v);

        let should_run = {
            let _pub_guard = self.publish_lock.lock().unwrap();
            let now_ms = self.clock.now_ms();
            let (pruned_publish, should_run) = {
                let mut e = self.entry.lock().unwrap();
                let newly_enabled = has_newly_enabled_provider(e.last_enabled, enabled);
                e.last_enabled = Some(enabled);
                let pruned = e.prune_disabled(enabled, now_ms);

                if !any_enabled {
                    e.pending_refresh = None;
                    let publish = pruned.then(|| (e.on_update.clone(), e.payload()));
                    (publish, false)
                } else {
                    if newly_enabled {
                        e.due_ms = None;
                        e.access_blocked = false;
                    }
                    let due = e.due_ms.is_none_or(|t| now_ms >= t);
                    let spaced = e
                        .requested_ms
                        .is_none_or(|t| now_ms.saturating_sub(t) >= MIN_REQUEST_SPACING_MS);
                    if !e.busy
                        && (newly_enabled
                            || (spaced && (due || refresh) && (!e.access_blocked || refresh)))
                    {
                        let publish = (pruned && self.runner.is_system())
                            .then(|| (e.on_update.clone(), e.payload()));
                        e.busy = true;
                        e.requested_ms = Some(now_ms);
                        (publish, true)
                    } else {
                        if e.busy && (newly_enabled || e.pending_refresh.is_some()) {
                            e.pending_refresh = Some(config.clone());
                        }
                        let publish = pruned.then(|| (e.on_update.clone(), e.payload()));
                        (publish, false)
                    }
                }
            };
            if let Some((Some(hook), payload)) = pruned_publish {
                hook(payload);
            }
            should_run
        };

        if should_run {
            self.dispatch_probe(config);
        }
        self.entry.lock().unwrap().payload()
    }

    fn dispatch_probe(&self, config: Config) {
        let shared = self.entry.clone();
        let publish_lock = self.publish_lock.clone();
        let clock = self.clock.clone();
        let runner = self.runner.clone();
        if runner.is_system() {
            std::thread::spawn(move || {
                execute_probe_and_publish(shared, publish_lock, clock, runner, config);
            });
        } else {
            // Simulated/deterministic runners execute inline without OS worker threads.
            execute_probe_and_publish(shared, publish_lock, clock, runner, config);
        }
    }
}

enum AgyProbeOutcome {
    NotInstalled,
    Row(Value),
}

fn execute_probe_and_publish(
    shared: Arc<Mutex<Entry>>,
    publish_lock: Arc<Mutex<()>>,
    clock: Arc<dyn Clock>,
    runner: Arc<dyn CommandRunner>,
    mut config: Config,
) {
    loop {
        let enabled = enabled_providers(&config);
        let mut py_providers: Vec<&'static str> = Vec::with_capacity(2);
        if enabled[0] {
            py_providers.push("codex");
        }
        if enabled[1] {
            py_providers.push("claude");
        }
        let run_python = !py_providers.is_empty();
        let run_agy = enabled[2];

        let host = canban_exec::host::Host::with_runner(config, runner.clone());
        let (python_result, agy_outcome) = if run_python && run_agy {
            if runner.is_system() {
                std::thread::scope(|scope| {
                    let py_args = &py_providers;
                    let py_handle = scope.spawn(|| host.python(PROBE, py_args));
                    let agy_handle = scope.spawn(|| probe_agy(&host));
                    let py = py_handle
                        .join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("usage python probe panicked")));
                    let agy = agy_handle.join().unwrap_or_else(|_| {
                        AgyProbeOutcome::Row(row(
                            "agy",
                            "unavailable",
                            None,
                            Vec::new(),
                            Some("Usage service unavailable"),
                        ))
                    });
                    (Some(py), Some(agy))
                })
            } else {
                (
                    Some(host.python(PROBE, &py_providers)),
                    Some(probe_agy(&host)),
                )
            }
        } else if run_python {
            (Some(host.python(PROBE, &py_providers)), None)
        } else if run_agy {
            (None, Some(probe_agy(&host)))
        } else {
            (None, None)
        };

        let incoming_rows: Option<Vec<Value>> = match (python_result, agy_outcome) {
            (Some(Ok(Value::Array(mut rows))), Some(AgyProbeOutcome::NotInstalled)) => {
                rows.push(row("agy", "none", None, Vec::new(), None));
                Some(rows)
            }
            (Some(Ok(Value::Array(mut rows))), Some(AgyProbeOutcome::Row(agy_row))) => {
                rows.push(agy_row);
                Some(rows)
            }
            (Some(_), Some(AgyProbeOutcome::Row(agy_row)))
                if agy_row["auth"].as_str() == Some("present") =>
            {
                let mut rows: Vec<Value> = py_providers
                    .iter()
                    .map(|p| {
                        row(
                            p,
                            "unavailable",
                            None,
                            Vec::new(),
                            Some("Usage unavailable"),
                        )
                    })
                    .collect();
                rows.push(agy_row);
                Some(rows)
            }
            (Some(Ok(Value::Array(rows))), None) => Some(rows),
            (None, Some(AgyProbeOutcome::NotInstalled)) => {
                Some(vec![row("agy", "none", None, Vec::new(), None)])
            }
            (None, Some(AgyProbeOutcome::Row(agy_row))) => Some(vec![agy_row]),
            (None, None) => Some(Vec::new()),
            _ => None,
        };

        let next_config = {
            let _pub_guard = publish_lock.lock().unwrap();
            let completed_ms = clock.now_ms();
            let (hook, payload, next_config) = {
                let mut e = shared.lock().unwrap();
                let active_enabled = e.last_enabled.unwrap_or(enabled);
                let any_active = active_enabled.iter().any(|&v| v);
                if !any_active {
                    e.prune_disabled(active_enabled, completed_ms);
                } else {
                    match incoming_rows {
                        Some(rows) => {
                            let filtered: Vec<Value> = rows
                                .into_iter()
                                .filter(|r| {
                                    r["provider"]
                                        .as_str()
                                        .is_some_and(|p| is_provider_in_mask(active_enabled, p))
                                })
                                .collect();
                            e.access_blocked = filtered.iter().any(|r| {
                                r["error"]
                                    .as_str()
                                    .is_some_and(|s| s.contains("Credential access"))
                            });
                            e.readings = reconcile(&e.readings, &filtered);
                            e.error = None;
                            e.updated = Some(
                                e.updated
                                    .map_or(completed_ms, |prev| prev.max(completed_ms)),
                            );
                            let rejected = e.readings.iter().any(|r| {
                                r["error"].as_str().is_some_and(|s| {
                                    s.contains("401")
                                        || s.contains("403")
                                        || s.contains("429")
                                        || s.contains("Credential")
                                })
                            });
                            e.due_ms = Some(completed_ms.saturating_add(if rejected {
                                REJECTED_BACKOFF_MS
                            } else {
                                REFRESH_INTERVAL_MS
                            }));
                        }
                        None => {
                            e.prune_disabled(active_enabled, completed_ms);
                            e.error = Some("Usage unavailable".into());
                            for r in &mut e.readings {
                                r["stale"] = json!(true);
                            }
                            e.due_ms = Some(completed_ms.saturating_add(ERROR_BACKOFF_MS));
                        }
                    }
                }
                let next = e
                    .pending_refresh
                    .take()
                    .filter(|cfg| enabled_providers(cfg).iter().any(|&v| v));
                if next.is_some() {
                    e.busy = true;
                    e.requested_ms = Some(completed_ms);
                } else {
                    e.busy = false;
                }
                (e.on_update.clone(), e.payload(), next)
            };
            if let Some(hook) = hook {
                hook(payload);
            }
            next_config
        };
        match next_config {
            Some(next) => config = next,
            None => break,
        }
    }
}

fn row(
    provider: &str,
    auth: &str,
    account: Option<&str>,
    windows: Vec<Value>,
    error: Option<&str>,
) -> Value {
    json!({
        "provider": provider,
        "account": account.unwrap_or("Current account"),
        "auth": auth,
        "windows": windows,
        "error": error,
    })
}

fn probe_agy(host: &canban_exec::host::Host) -> AgyProbeOutcome {
    let Some(agy_path) = host.runner().find_executable_with_env("agy", &host.hc_env) else {
        return AgyProbeOutcome::NotInstalled;
    };
    let agy_bin = agy_path.to_string_lossy();
    let output = match host.run_with_timeout(
        Path::new("/"),
        &[agy_bin.as_ref(), "usage", "--json"],
        Some(""),
        AGY_USAGE_TIMEOUT,
    ) {
        Ok(out) => out,
        Err(err) => {
            let msg = if err.to_string().contains("timed out") {
                "Usage request timed out"
            } else {
                "Usage service unavailable"
            };
            return AgyProbeOutcome::Row(row("agy", "unavailable", None, Vec::new(), Some(msg)));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
        let combined = format!("{stderr}\n{stdout}");
        if combined.contains("sign in")
            || combined.contains("not logged in")
            || combined.contains("unauthenticated")
            || combined.contains("please login")
        {
            return AgyProbeOutcome::Row(row("agy", "none", None, Vec::new(), None));
        }
        return AgyProbeOutcome::Row(row(
            "agy",
            "unavailable",
            None,
            Vec::new(),
            Some("Usage service unavailable"),
        ));
    }

    match parse_agy_usage_json(&output.stdout) {
        Ok(parsed) => AgyProbeOutcome::Row(parsed),
        Err(_) => AgyProbeOutcome::Row(row(
            "agy",
            "unavailable",
            None,
            Vec::new(),
            Some("Usage response unavailable"),
        )),
    }
}

fn short_agy_group_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("gemini") {
        "Gemini".into()
    } else if lower.contains("claude") && lower.contains("gpt") {
        "Claude/GPT".into()
    } else {
        trimmed.to_owned()
    }
}

fn short_agy_window_name(bucket: &Value) -> String {
    match bucket["window"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "weekly" => "Weekly".into(),
        "5h" | "five_hour" => "5h".into(),
        other if !other.is_empty() => other.to_owned(),
        _ => {
            let name = bucket["name"].as_str().map(str::trim).unwrap_or("Quota");
            name.strip_suffix(" Limit Remaining")
                .or_else(|| name.strip_suffix(" Remaining"))
                .unwrap_or(name)
                .trim()
                .to_owned()
        }
    }
}

/// Parse `agy usage --json` stdout into a normalized Canban usage provider row.
///
/// Marks the Gemini weekly bucket with `"summary": true` so the utility bar displays
/// Gemini weekly remaining quota while hover tooltips display all model groups and buckets.
pub fn parse_agy_usage_json(stdout: &[u8]) -> anyhow::Result<Value> {
    let root: Value = serde_json::from_slice(stdout)?;
    let status = root["status"].as_str().unwrap_or_default();
    anyhow::ensure!(
        status.eq_ignore_ascii_case("SUCCESS"),
        "Unexpected agy usage status: {status}"
    );
    let groups = root["command"]["data"]["groups"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let mut windows = Vec::new();
    for group in &groups {
        let group_raw = group["name"].as_str().unwrap_or_default();
        let group_short = short_agy_group_name(group_raw);
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        for bucket in buckets {
            let window_short = short_agy_window_name(bucket);
            let display_name = if group_short.is_empty() {
                window_short.clone()
            } else {
                format!("{group_short} · {window_short}")
            };
            let id = bucket["id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let resets_at = bucket["reset_time"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if bucket["disabled"].as_bool() == Some(true) {
                let mut entry = json!({
                    "name": display_name,
                    "disabled": true,
                    "resets_at": resets_at,
                });
                if let Some(id) = id {
                    entry["id"] = json!(id);
                }
                windows.push(entry);
                continue;
            }

            let Some(remaining_fraction) = bucket["remaining_fraction"].as_f64() else {
                continue;
            };
            if !remaining_fraction.is_finite() || !(0.0..=1.0).contains(&remaining_fraction) {
                continue;
            }
            let remaining = (remaining_fraction * 10_000.0).round() / 100.0;
            let used = ((100.0 - remaining).clamp(0.0, 100.0) * 100.0).round() / 100.0;
            let window_raw = bucket["window"].as_str().unwrap_or_default();
            let is_gemini_weekly = id == Some("gemini-weekly")
                || (group_short == "Gemini" && window_raw.eq_ignore_ascii_case("weekly"));

            let mut entry = json!({
                "name": display_name,
                "used": used,
                "remaining": remaining,
                "resets_at": resets_at,
            });
            if let Some(id) = id {
                entry["id"] = json!(id);
            }
            if is_gemini_weekly {
                entry["summary"] = json!(true);
            }
            windows.push(entry);
        }
    }

    if windows.is_empty() {
        return Ok(row("agy", "none", None, Vec::new(), None));
    }

    Ok(row(
        "agy",
        "present",
        Some("Current account"),
        windows,
        None,
    ))
}

fn reconcile(old: &[Value], incoming: &[Value]) -> Vec<Value> {
    let mut rows = Vec::new();
    for r in incoming {
        match r["auth"].as_str() {
            Some("present") => {
                let mut r = r.clone();
                if r["error"].is_string()
                    && let Some(previous) = old
                        .iter()
                        .find(|p| p["provider"] == r["provider"] && p["account"] == r["account"])
                {
                    r["windows"] = previous["windows"].clone();
                    r["stale"] = json!(true);
                }
                rows.push(r);
            }
            Some("unavailable") => {
                for previous in old.iter().filter(|p| p["provider"] == r["provider"]) {
                    let mut p = previous.clone();
                    p["stale"] = json!(true);
                    p["error"] = r["error"].clone();
                    rows.push(p);
                }
            }
            _ => {}
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logout_hides_but_errors_preserve_known_readings_and_never_expose_credentials() {
        let old = vec![
            json!({"provider":"codex","account":"a","auth":"present","windows":[{"used":42}]}),
        ];
        assert!(reconcile(&old, &[json!({"provider":"codex","auth":"none"})]).is_empty());
        let r = reconcile(
            &old,
            &[
                json!({"provider":"codex","auth":"unavailable","error":"Credential access unavailable"}),
            ],
        );
        assert_eq!(r[0]["windows"], old[0]["windows"]);
        assert_eq!(r[0]["stale"], true);
        assert!(reconcile(&[], &[json!({"provider":"claude","auth":"unavailable"})]).is_empty());
        let r = reconcile(
            &old,
            &[
                json!({"provider":"codex","account":"a","auth":"present","windows":[],"error":"HTTP 429"}),
            ],
        );
        assert_eq!(r[0]["windows"], old[0]["windows"]);
    }
}
