//! Tailscale Serve integration via `canban_exec::CommandRunner` (zero `std::process::Command`).

use anyhow::{Context, Result, ensure};
use canban_exec::{CommandRunner, CommandSpec};
use serde_json::Value;

/// Configures `tailscale serve --bg http://127.0.0.1:<port>` and returns the HTTPS MagicDNS URL.
pub fn enable_tailscale_serve(runner: &dyn CommandRunner, port: u16) -> Result<String> {
    let target = format!("http://127.0.0.1:{port}");
    let spec = CommandSpec::new("tailscale").args(["serve", "--bg", target.as_str()]);
    let output = runner
        .run(&spec)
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
    let spec = CommandSpec::new("tailscale").args(["serve", "--https=443", "off"]);
    let output = runner
        .run(&spec)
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
    let spec = CommandSpec::new("tailscale").args(["status", "--json"]);
    let output = runner
        .run(&spec)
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
