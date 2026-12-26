//! Cloudflare Named Tunnel (`cloudflared`) integration, URL validation, and injectable
//! subprocess management seam (`canban-exec` only; never passes tokens in CLI arguments).

use anyhow::{Context, Result, bail, ensure};
use canban_exec::CommandRunner;
use std::{
    io::{BufRead, BufReader},
    net::Ipv6Addr,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zeroize::Zeroizing;

const CLOUDFLARED_FALLBACK_PATHS: &[&str] = &[
    "/opt/homebrew/bin/cloudflared",
    "/usr/local/bin/cloudflared",
    "/usr/bin/cloudflared",
];

const MAX_STDERR_LINE_BYTES: usize = 4096;
const MAX_ERROR_MESSAGE_CHARS: usize = 240;
const GRACEFUL_TERM_WAIT_STEPS: usize = 50;
const GRACEFUL_TERM_POLL_DELAY: Duration = Duration::from_millis(10);

/// Exit details observed after a managed `cloudflared` process terminates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudflareExitStatus {
    pub code: Option<i32>,
    pub fatal_auth_error: bool,
    pub message: Option<String>,
}

/// Handle to a running managed Cloudflare Named Tunnel subprocess.
/// Implemented by OS subprocesses in production and mockable in DST.
pub trait CloudflareTunnelHandle: Send + Sync {
    /// Non-blocking exit check; returns `Some(...)` once the tunnel process has exited.
    fn try_wait(&self) -> Option<CloudflareExitStatus>;
    /// Returns `true` once `cloudflared` reports an active registered tunnel connection.
    fn poll_connected(&self) -> bool;
    /// Returns the most recent sanitized error line observed on stderr, if any.
    fn last_error(&self) -> Option<String>;
    /// Gracefully terminates and reaps the subprocess (idempotent).
    fn terminate(&self);
}

/// Factory seam for probing and spawning Cloudflare Named Tunnel (`cloudflared`) processes.
/// Production defaults to [`SystemCloudflareTunnelFactory`]; DST injects a deterministic fake.
pub trait CloudflareTunnelFactory: Send + Sync {
    fn is_available(&self) -> bool;
    fn spawn_named(&self, token: &str) -> Result<Box<dyn CloudflareTunnelHandle>>;
}

/// Validates and canonicalizes a public Cloudflare Named Tunnel HTTPS base URL.
///
/// Enforces:
/// - `https://` scheme only
/// - Non-empty valid hostname (or bracketed IPv6 literal) and optional non-zero port
/// - No credentials (`user:pass@`), query string (`?`), fragment (`#`), or non-root path
/// - No whitespace or control characters (strips a single trailing `/`)
pub fn normalize_public_url(raw: &str) -> Result<String> {
    ensure!(
        !raw.chars().any(char::is_control),
        "Cloudflare Tunnel URL must not contain control characters"
    );
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "Cloudflare Tunnel URL is required");
    ensure!(
        !trimmed.chars().any(char::is_whitespace),
        "Cloudflare Tunnel URL must not contain whitespace"
    );
    ensure!(
        trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://"),
        "Cloudflare Tunnel URL must start with https://"
    );

    let rest = &trimmed[8..];
    ensure!(
        !rest.contains('?'),
        "Cloudflare Tunnel URL must not contain a query string"
    );
    ensure!(
        !rest.contains('#'),
        "Cloudflare Tunnel URL must not contain a fragment"
    );
    ensure!(
        !rest.contains('@'),
        "Cloudflare Tunnel URL must not contain credentials"
    );
    ensure!(
        !rest.contains('\\'),
        "Cloudflare Tunnel URL contains an invalid character"
    );

    let authority = if let Some(slash_idx) = rest.find('/') {
        let path = &rest[slash_idx..];
        ensure!(path == "/", "Cloudflare Tunnel URL must not contain a path");
        &rest[..slash_idx]
    } else {
        rest
    };
    ensure!(
        !authority.is_empty(),
        "Cloudflare Tunnel URL must include a valid hostname"
    );

    if let Some(after_open) = authority.strip_prefix('[') {
        let close_idx = after_open
            .find(']')
            .context("Cloudflare Tunnel URL has an unclosed IPv6 host")?;
        let ip_str = &after_open[..close_idx];
        let ip: Ipv6Addr = ip_str
            .parse()
            .context("Cloudflare Tunnel URL has an invalid IPv6 host")?;
        let remainder = &after_open[close_idx + 1..];
        let port = parse_optional_port(remainder)?;
        return Ok(match port {
            Some(p) if p != 443 => format!("https://[{ip}]:{p}"),
            _ => format!("https://[{ip}]"),
        });
    }

    let (host, port) = if let Some(colon_idx) = authority.find(':') {
        let host = &authority[..colon_idx];
        let remainder = &authority[colon_idx..];
        (host, parse_optional_port(remainder)?)
    } else {
        (authority, None)
    };

    validate_hostname(host)?;
    let lower_host = host.to_ascii_lowercase();
    Ok(match port {
        Some(p) if p != 443 => format!("https://{lower_host}:{p}"),
        _ => format!("https://{lower_host}"),
    })
}

fn parse_optional_port(remainder: &str) -> Result<Option<u16>> {
    if remainder.is_empty() {
        return Ok(None);
    }
    let port_str = remainder
        .strip_prefix(':')
        .context("Cloudflare Tunnel URL has an invalid authority")?;
    ensure!(
        !port_str.is_empty() && port_str.bytes().all(|b| b.is_ascii_digit()),
        "Cloudflare Tunnel URL has an invalid port"
    );
    let port: u16 = port_str
        .parse()
        .context("Cloudflare Tunnel URL port is out of range")?;
    ensure!(port > 0, "Cloudflare Tunnel URL port must be non-zero");
    Ok(Some(port))
}

fn validate_hostname(host: &str) -> Result<()> {
    ensure!(
        !host.is_empty() && host.len() <= 253,
        "Cloudflare Tunnel URL must include a valid hostname"
    );
    ensure!(
        !host.starts_with('.') && !host.ends_with('.'),
        "Cloudflare Tunnel URL hostname must not start or end with a dot"
    );
    for label in host.split('.') {
        ensure!(
            !label.is_empty() && label.len() <= 63,
            "Cloudflare Tunnel URL hostname contains an invalid label"
        );
        ensure!(
            !label.starts_with('-') && !label.ends_with('-'),
            "Cloudflare Tunnel URL hostname labels must not start or end with a hyphen"
        );
        ensure!(
            label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Cloudflare Tunnel URL hostname contains invalid characters"
        );
    }
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locates `cloudflared` using `runner.find_executable("cloudflared")` and standard
/// macOS/Linux fallback paths without leaking host binaries into non-system runners.
pub fn detect_cloudflared(runner: &dyn CommandRunner) -> Option<PathBuf> {
    if let Some(found) = runner.find_executable("cloudflared") {
        return Some(found);
    }
    for candidate in CLOUDFLARED_FALLBACK_PATHS {
        if let Some(found) = runner.find_executable(candidate) {
            return Some(found);
        }
        if runner.is_system() && is_executable_file(Path::new(candidate)) {
            return Some(PathBuf::from(candidate));
        }
    }
    None
}

/// Returns `true` when a `cloudflared` stderr log line indicates a registered tunnel edge connection.
pub fn is_connected_log_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("registered tunnel connection")
        || (lower.contains("connection") && lower.contains("registered"))
}

/// Returns `true` when a `cloudflared` stderr log line indicates a non-retryable auth/token error.
pub fn is_fatal_auth_log_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("provided tunnel token is not valid")
        || lower.contains("invalid tunnel token")
        || lower.contains("invalid token")
        || lower.contains("failed to decode tunnel token")
        || lower.contains("failed to parse tunnel token")
        || lower.contains("bad tunnel token")
        || lower.contains("unauthorized")
        || lower.contains("not authorized")
        || lower.contains("authentication failed")
}

fn is_error_log_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains(" err ")
        || lower.contains(" ftl ")
        || lower.starts_with("err ")
        || lower.starts_with("ftl ")
        || lower.contains("error")
        || lower.contains("failed")
        || is_fatal_auth_log_line(line)
}

fn sanitize_log_line(line: &str, token: &str) -> String {
    let redacted = if !token.is_empty() && line.contains(token) {
        line.replace(token, "[redacted]")
    } else {
        line.to_owned()
    };
    let cleaned: String = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        let mut truncated: String = trimmed.chars().take(MAX_ERROR_MESSAGE_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        trimmed.to_owned()
    }
}

/// Production [`CloudflareTunnelFactory`] launching
/// `cloudflared tunnel --no-autoupdate --protocol http2 run` via `canban_exec::command`
/// with the tunnel token injected solely via `TUNNEL_TOKEN`.
/// HTTP/2 (TCP 7844) is forced so tunnels stay resilient behind proxies/TUNs where UDP/QUIC fails.
pub struct SystemCloudflareTunnelFactory {
    exec_runner: Arc<dyn CommandRunner>,
}

impl SystemCloudflareTunnelFactory {
    pub fn new(exec_runner: Arc<dyn CommandRunner>) -> Self {
        Self { exec_runner }
    }
}

struct SystemCloudflareTunnelHandle {
    child: Mutex<Option<Child>>,
    exit_status: Mutex<Option<CloudflareExitStatus>>,
    connected: Arc<AtomicBool>,
    fatal_auth: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl CloudflareTunnelHandle for SystemCloudflareTunnelHandle {
    fn try_wait(&self) -> Option<CloudflareExitStatus> {
        if let Some(cached) = self.exit_status.lock().unwrap().clone() {
            return Some(cached);
        }
        let mut child_guard = self.child.lock().unwrap();
        let child = child_guard.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                *child_guard = None;
                let exit = CloudflareExitStatus {
                    code: status.code(),
                    fatal_auth_error: self.fatal_auth.load(Ordering::SeqCst),
                    message: self.last_error.lock().unwrap().clone(),
                };
                *self.exit_status.lock().unwrap() = Some(exit.clone());
                Some(exit)
            }
            Ok(None) => None,
            Err(err) => {
                *child_guard = None;
                let exit = CloudflareExitStatus {
                    code: None,
                    fatal_auth_error: self.fatal_auth.load(Ordering::SeqCst),
                    message: Some(format!("Failed polling cloudflared process: {err}")),
                };
                *self.exit_status.lock().unwrap() = Some(exit.clone());
                Some(exit)
            }
        }
    }

    fn poll_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    fn terminate(&self) {
        let child_opt = { self.child.lock().unwrap().take() };
        let Some(mut child) = child_opt else {
            return;
        };
        if let Ok(Some(status)) = child.try_wait() {
            let mut cached = self.exit_status.lock().unwrap();
            if cached.is_none() {
                *cached = Some(CloudflareExitStatus {
                    code: status.code(),
                    fatal_auth_error: self.fatal_auth.load(Ordering::SeqCst),
                    message: self.last_error.lock().unwrap().clone(),
                });
            }
            return;
        }

        #[cfg(unix)]
        {
            let pid = child.id();
            if pid > 0 && pid <= i32::MAX as u32 {
                // SAFETY: `pid` is the live direct child process owned by `child` and has not been reaped.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            for _ in 0..GRACEFUL_TERM_WAIT_STEPS {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let mut cached = self.exit_status.lock().unwrap();
                        if cached.is_none() {
                            *cached = Some(CloudflareExitStatus {
                                code: status.code(),
                                fatal_auth_error: self.fatal_auth.load(Ordering::SeqCst),
                                message: self.last_error.lock().unwrap().clone(),
                            });
                        }
                        return;
                    }
                    Ok(None) => std::thread::sleep(GRACEFUL_TERM_POLL_DELAY),
                    Err(_) => break,
                }
            }
        }

        let _ = child.kill();
        if let Ok(status) = child.wait() {
            let mut cached = self.exit_status.lock().unwrap();
            if cached.is_none() {
                *cached = Some(CloudflareExitStatus {
                    code: status.code(),
                    fatal_auth_error: self.fatal_auth.load(Ordering::SeqCst),
                    message: self.last_error.lock().unwrap().clone(),
                });
            }
        }
    }
}

impl Drop for SystemCloudflareTunnelHandle {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl CloudflareTunnelFactory for SystemCloudflareTunnelFactory {
    fn is_available(&self) -> bool {
        detect_cloudflared(self.exec_runner.as_ref()).is_some()
    }

    fn spawn_named(&self, token: &str) -> Result<Box<dyn CloudflareTunnelHandle>> {
        let trimmed = token.trim();
        ensure!(
            !trimmed.is_empty(),
            "Cloudflare Tunnel token must not be empty"
        );
        ensure!(
            !trimmed.chars().any(|c| c.is_control() || c.is_whitespace()),
            "Cloudflare Tunnel token must not contain whitespace or control characters"
        );
        if !self.exec_runner.is_system() {
            bail!(
                "SystemCloudflareTunnelFactory cannot spawn OS processes under a non-system runner"
            );
        }
        let bin = detect_cloudflared(self.exec_runner.as_ref())
            .context("cloudflared not found in PATH or standard installation locations")?;

        let mut cmd = canban_exec::command(&bin);
        canban_exec::strip_herdr_terminal_scope_env(&mut cmd);
        cmd.args(["tunnel", "--no-autoupdate", "--protocol", "http2", "run"])
            .env("TUNNEL_TOKEN", trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to launch cloudflared ({})", bin.display()))?;

        let connected = Arc::new(AtomicBool::new(false));
        let fatal_auth = Arc::new(AtomicBool::new(false));
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        if let Some(stderr) = child.stderr.take() {
            let connected_bg = connected.clone();
            let fatal_auth_bg = fatal_auth.clone();
            let last_error_bg = last_error.clone();
            let token_redaction = Zeroizing::new(trimmed.to_owned());
            let _ = std::thread::Builder::new()
                .name("cloudflared-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut buf = Vec::with_capacity(512);
                    loop {
                        buf.clear();
                        match reader.read_until(b'\n', &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if buf.len() > MAX_STDERR_LINE_BYTES {
                                    buf.truncate(MAX_STDERR_LINE_BYTES);
                                }
                                let line = String::from_utf8_lossy(&buf);
                                if is_connected_log_line(&line) {
                                    connected_bg.store(true, Ordering::SeqCst);
                                    if !fatal_auth_bg.load(Ordering::SeqCst)
                                        && let Ok(mut guard) = last_error_bg.lock()
                                    {
                                        *guard = None;
                                    }
                                    continue;
                                }
                                if is_fatal_auth_log_line(&line) {
                                    fatal_auth_bg.store(true, Ordering::SeqCst);
                                    let sanitized = sanitize_log_line(&line, &token_redaction);
                                    if !sanitized.is_empty()
                                        && let Ok(mut guard) = last_error_bg.lock()
                                    {
                                        *guard = Some(sanitized);
                                    }
                                    continue;
                                }
                                if is_error_log_line(&line) && !fatal_auth_bg.load(Ordering::SeqCst)
                                {
                                    let sanitized = sanitize_log_line(&line, &token_redaction);
                                    if !sanitized.is_empty()
                                        && let Ok(mut guard) = last_error_bg.lock()
                                    {
                                        *guard = Some(sanitized);
                                    }
                                }
                            }
                        }
                    }
                });
        }

        Ok(Box::new(SystemCloudflareTunnelHandle {
            child: Mutex::new(Some(child)),
            exit_status: Mutex::new(None),
            connected,
            fatal_auth,
            last_error,
        }))
    }
}
