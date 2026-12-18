//! Local subscription quota readings. Never returns or persists credentials.
use canban_exec::CommandRunner;
use canban_types::{Clock, Config};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

const PROBE: &str = include_str!("probe.py");
const AGY_USAGE_TIMEOUT: Duration = Duration::from_secs(20);
const MIN_REQUEST_SPACING_MS: u64 = 10_000;
const REFRESH_INTERVAL_MS: u64 = 600_000;
const REJECTED_BACKOFF_MS: u64 = 1_800_000;
const ERROR_BACKOFF_MS: u64 = 300_000;

type UsageUpdateHook = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Default)]
struct Entry {
    readings: Vec<Value>,
    error: Option<String>,
    busy: bool,
    access_blocked: bool,
    updated: Option<u64>,
    due_ms: Option<u64>,
    requested_ms: Option<u64>,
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
}

#[derive(Clone)]
pub struct Service {
    entry: Arc<Mutex<Entry>>,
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
            clock,
            runner,
        }
    }

    pub fn set_on_update(&self, hook: impl Fn(Value) + Send + Sync + 'static) {
        self.entry.lock().unwrap().on_update = Some(Arc::new(hook));
    }

    pub fn request(&self, config: Config, refresh: bool) -> Value {
        let now_ms = self.clock.now_ms();
        let should_run = {
            let mut e = self.entry.lock().unwrap();
            let due = e.due_ms.is_none_or(|t| now_ms >= t);
            let spaced = e
                .requested_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= MIN_REQUEST_SPACING_MS);
            if !e.busy && spaced && (due || refresh) && (!e.access_blocked || refresh) {
                e.busy = true;
                e.requested_ms = Some(now_ms);
                true
            } else {
                false
            }
        };

        if should_run {
            let shared = self.entry.clone();
            let clock = self.clock.clone();
            let runner = self.runner.clone();
            if runner.is_system() {
                std::thread::spawn(move || {
                    execute_probe_and_publish(shared, clock, runner, config);
                });
            } else {
                // Simulated/deterministic runners execute inline without OS worker threads.
                execute_probe_and_publish(shared, clock, runner, config);
            }
        }
        self.entry.lock().unwrap().payload()
    }
}

enum AgyProbeOutcome {
    NotInstalled,
    Row(Value),
}

fn execute_probe_and_publish(
    shared: Arc<Mutex<Entry>>,
    clock: Arc<dyn Clock>,
    runner: Arc<dyn CommandRunner>,
    config: Config,
) {
    let host = canban_exec::host::Host::with_runner(config, runner.clone());
    let (python_result, agy_outcome) = if runner.is_system() {
        std::thread::scope(|scope| {
            let py_handle = scope.spawn(|| host.python(PROBE, &[]));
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
            (py, agy)
        })
    } else {
        (host.python(PROBE, &[]), probe_agy(&host))
    };

    let incoming_rows: Option<Vec<Value>> = match (python_result, agy_outcome) {
        (Ok(Value::Array(mut rows)), AgyProbeOutcome::NotInstalled) => {
            rows.push(row("agy", "none", None, Vec::new(), None));
            Some(rows)
        }
        (Ok(Value::Array(mut rows)), AgyProbeOutcome::Row(agy_row)) => {
            rows.push(agy_row);
            Some(rows)
        }
        (_, AgyProbeOutcome::Row(agy_row)) if agy_row["auth"].as_str() == Some("present") => {
            Some(vec![
                row(
                    "codex",
                    "unavailable",
                    None,
                    Vec::new(),
                    Some("Usage unavailable"),
                ),
                row(
                    "claude",
                    "unavailable",
                    None,
                    Vec::new(),
                    Some("Usage unavailable"),
                ),
                agy_row,
            ])
        }
        _ => None,
    };

    let completed_ms = clock.now_ms();
    let (hook, payload) = {
        let mut e = shared.lock().unwrap();
        e.busy = false;
        match incoming_rows {
            Some(rows) => {
                e.access_blocked = rows.iter().any(|r| {
                    r["error"]
                        .as_str()
                        .is_some_and(|s| s.contains("Credential access"))
                });
                e.readings = reconcile(&e.readings, &rows);
                e.error = None;
                e.updated = Some(completed_ms);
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
                e.error = Some("Usage unavailable".into());
                for r in &mut e.readings {
                    r["stale"] = json!(true);
                }
                e.due_ms = Some(completed_ms.saturating_add(ERROR_BACKOFF_MS));
            }
        }
        (e.on_update.clone(), e.payload())
    };
    if let Some(hook) = hook {
        hook(payload);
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
