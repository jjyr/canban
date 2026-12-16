//! Tailscale Serve integration via `canban_exec::CommandRunner` (zero `std::process::Command`).

use anyhow::{Context, Result, ensure};
use canban_exec::{CommandRunner, CommandSpec, ExecOutput};
use serde_json::Value;
use std::path::Path;

const MACOS_TAILSCALE_FALLBACKS: &[&str] = &[
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];

/// Runs `tailscale` via `runner`, falling back to well-known macOS locations if
/// launching `"tailscale"` from `PATH` fails (e.g. under minimal `launchd` `PATH`).
fn run_tailscale(runner: &dyn CommandRunner, args: &[&str]) -> Result<ExecOutput> {
    let primary = CommandSpec::new("tailscale").args(args.iter().copied());
    let first_err = match runner.run(&primary) {
        Ok(output) => return Ok(output),
        Err(err) => err,
    };

    if cfg!(target_os = "macos") {
        for candidate in MACOS_TAILSCALE_FALLBACKS {
            if runner.is_system() && !Path::new(candidate).is_file() {
                continue;
            }
            let spec = CommandSpec::new(*candidate).args(args.iter().copied());
            if let Ok(output) = runner.run(&spec) {
                return Ok(output);
            }
        }
    }

    Err(first_err)
}

/// Configures `tailscale serve --bg http://127.0.0.1:<port>` and returns the HTTPS MagicDNS URL.
pub fn enable_tailscale_serve(runner: &dyn CommandRunner, port: u16) -> Result<String> {
    let target = format!("http://127.0.0.1:{port}");
    let output = run_tailscale(runner, &["serve", "--bg", target.as_str()])
        .context("Failed to execute `tailscale serve`")?;
    ensure!(
        output.success(),
        "`tailscale serve --bg {target}` failed (exit {}): {}",
        output.status_code,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    tailscale_https_url(runner)
}

/// Disables the Tailscale Serve HTTPS handler (`tailscale serve --https=443 off`).
pub fn disable_tailscale_serve(runner: &dyn CommandRunner) -> Result<()> {
    let output = run_tailscale(runner, &["serve", "--https=443", "off"])
        .context("Failed to execute `tailscale serve --https=443 off`")?;
    ensure!(
        output.success(),
        "`tailscale serve --https=443 off` failed (exit {}): {}",
        output.status_code,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Queries `tailscale status --json` and returns `https://<Self.DNSName>`.
pub fn tailscale_https_url(runner: &dyn CommandRunner) -> Result<String> {
    let output = run_tailscale(runner, &["status", "--json"])
        .context("Failed to execute `tailscale status --json`")?;
    ensure!(
        output.success(),
        "`tailscale status --json` failed (exit {}): {}",
        output.status_code,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let raw = String::from_utf8(output.stdout).context("Invalid UTF-8 from tailscale status")?;
    parse_tailscale_https_url(&raw)
}

/// Parses `Self.DNSName` from `tailscale status --json` into an `https://` base URL.
pub fn parse_tailscale_https_url(raw: &str) -> Result<String> {
    let v: Value = serde_json::from_str(raw).context("Invalid tailscale status JSON")?;
    let backend_state = v["BackendState"].as_str().unwrap_or_default();
    ensure!(
        backend_state.is_empty() || backend_state == "Running",
        "Tailscale is not running (state: {backend_state})"
    );
    let dns_name = v["Self"]["DNSName"]
        .as_str()
        .map(|s| s.trim().trim_end_matches('.'))
        .filter(|s| !s.is_empty())
        .context("Tailscale Self.DNSName is unavailable (ensure MagicDNS is enabled)")?;
    Ok(format!("https://{dns_name}"))
}
