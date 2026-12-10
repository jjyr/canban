//! Built-in pure-Rust Unix PTY session manager, streaming, and relay transport for Canban.
use anyhow::{Context, Result, ensure};
use canban_types::Config;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, BufWriter, Read, Write},
    process::Command,
    sync::Arc,
    time::Duration,
};

pub(crate) const MAX_JSON_FRAME_BYTES: u64 = 48 * 1024 * 1024;

pub(crate) fn write_json_line<W: Write + ?Sized>(
    writer: &mut W,
    value: &Value,
) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

pub(crate) fn read_bounded_json_line_into(
    reader: &mut impl BufRead,
    line: &mut String,
    max_bytes: u64,
) -> std::io::Result<()> {
    line.clear();
    let n = reader.by_ref().take(max_bytes + 1).read_line(line)?;
    if line.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "PTY frame too large",
        ));
    }
    if n == 0 || !line.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "PTY disconnected before completing frame",
        ));
    }
    Ok(())
}

pub(crate) fn read_bounded_json_line(
    reader: &mut impl BufRead,
    max_bytes: u64,
) -> std::io::Result<String> {
    let mut line = String::new();
    read_bounded_json_line_into(reader, &mut line, max_bytes)?;
    Ok(line)
}

/// Default Ghostty terminal identity injected when starting or launching PTYs
/// unless explicitly overridden by caller `env` or configured `hc_env`.
pub const DEFAULT_TERMINAL_IDENTITY_ENV: [(&str, &str); 3] = [
    ("TERM", "xterm-256color"),
    ("TERM_PROGRAM", "ghostty"),
    ("COLORTERM", "truecolor"),
];

/// Merge default Ghostty terminal identity + `hc_env` defaults into a launch environment map
/// without overwriting any key already set by the caller (`env` > `hc_env` > defaults).
///
/// `PATH` in `hc_env` is intentionally deferred to `merge_local_path_env` so remote-machine
/// launches do not receive the local host's `PATH`.
pub fn merge_default_terminal_env(
    env: &mut BTreeMap<String, String>,
    hc_env: &BTreeMap<String, String>,
) {
    for (k, v) in hc_env {
        if k == "PATH" || env.contains_key(k) {
            continue;
        }
        let is_empty_identity =
            v.is_empty() && DEFAULT_TERMINAL_IDENTITY_ENV.iter().any(|(ik, _)| *ik == k);
        if !is_empty_identity {
            env.insert(k.clone(), v.clone());
        }
    }
    for (k, default_v) in DEFAULT_TERMINAL_IDENTITY_ENV {
        if !env.contains_key(k) {
            env.insert(k.to_owned(), default_v.to_owned());
        }
    }
}

/// Apply default Ghostty terminal identity + `hc_env` onto a spawned `Command`
/// so GUI-launched processes (`Finder` / `LaunchServices`) advertise Ghostty consistently
/// while still honoring explicit `hc_env` overrides.
pub fn apply_default_terminal_env_to_command(cmd: &mut Command, hc_env: &BTreeMap<String, String>) {
    for (k, default_v) in DEFAULT_TERMINAL_IDENTITY_ENV {
        if !hc_env.get(k).is_some_and(|v| !v.is_empty()) {
            cmd.env(k, default_v);
        }
    }
    for (k, v) in hc_env {
        let is_empty_identity =
            v.is_empty() && DEFAULT_TERMINAL_IDENTITY_ENV.iter().any(|(ik, _)| *ik == k);
        if !is_empty_identity {
            cmd.env(k, v);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

impl TerminalSize {
    pub const MIN_COLS: u16 = 20;
    pub const MAX_COLS: u16 = 500;
    pub const MIN_ROWS: u16 = 5;
    pub const MAX_ROWS: u16 = 200;

    pub fn normalized(cols: u16, rows: u16) -> Option<Self> {
        if cols < 2 || rows < 1 {
            return None;
        }
        Some(Self {
            cols: cols.clamp(Self::MIN_COLS, Self::MAX_COLS),
            rows: rows.clamp(Self::MIN_ROWS, Self::MAX_ROWS),
        })
    }
}

/// Control-plane subscription returned by a [`PtyBackend`].
pub struct BackendSubscription {
    pub core: String,
    pub snapshot: Value,
    pub receiver: std::sync::mpsc::Receiver<Result<Value>>,
}

/// Injectable PTY backend seam (production [`LocalPtyBackend`] or DST simulator).
pub trait PtyBackend: Send + Sync + 'static {
    fn call(&self, method: &str, params: Value) -> Result<Value>;
    fn subscribe(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<BackendSubscription>;
    fn activity(&self, core: &str, terminal: &str) -> crate::activity::Activity;

    /// Attach a viewer directly to a terminal hosted by this backend.
    fn attach(
        &self,
        terminal: &str,
        cols: u16,
        rows: u16,
        display: Option<&crate::stream::DisplayFacts>,
    ) -> Result<crate::stream::Attachment> {
        let _ = (terminal, cols, rows, display);
        anyhow::bail!("PtyBackend does not support direct in-process attachment")
    }
}

/// Compatibility alias for callers migrating from `HerdrBackend` to [`PtyBackend`].
pub use PtyBackend as HerdrBackend;

#[derive(Clone)]
pub struct Client {
    pub config: Config,
    pub backend: Option<Arc<dyn PtyBackend>>,
    runner: Arc<dyn canban_exec::CommandRunner>,
}

/// Retain runtime facts, not argv/env copies of the potentially very long prompt.
pub fn observation(value: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in [
        "address",
        "state",
        "status",
        "status_ms",
        "exit_code",
        "signal",
        "reason",
        "pid",
        "turn",
        "cwd",
        "finished_ms",
    ] {
        if let Some(v) = value.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(cwd) = value["foreground"]["cwd"].as_str() {
        out.insert("foreground".into(), json!({"cwd": cwd}));
    }
    Value::Object(out)
}

/// Observed foreground directory, with the terminal directory fallback.
pub fn cwd(value: &Value) -> Option<&str> {
    value["foreground"]["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| value["cwd"].as_str().filter(|s| !s.is_empty()))
}

/// Merge local host environment into `env` according to `policy` using an explicit
/// [`canban_exec::CommandRunner`]. Production [`canban_exec::SystemRunner`] delegates
/// unchanged to [`merge_local_env_with_policy`]; non-system runners (such as `SimExec` in DST)
/// read purely from `runner.shell_env()` without spawning a login shell probe.
pub fn merge_local_env_with_policy_with_runner(
    env: &mut BTreeMap<String, String>,
    hc_env: &BTreeMap<String, String>,
    policy: LocalEnvPolicy,
    runner: &dyn canban_exec::CommandRunner,
) {
    if runner.is_system() {
        merge_local_env_with_policy(env, hc_env, policy);
        return;
    }
    let snapshot = runner.shell_env();
    if policy == LocalEnvPolicy::InheritHostShell
        && !hc_env.contains_key("CANBAN_HERDR_SEARCH_PATHS")
    {
        merge_shell_env_snapshot(env, hc_env, &snapshot);
    }
    if !env.get("PATH").is_some_and(|v| !v.is_empty())
        && !hc_env.contains_key("CANBAN_HERDR_SEARCH_PATHS")
        && let Some(path) = canban_exec::merged_path_string_from_snapshot(&snapshot, hc_env)
    {
        env.insert("PATH".into(), path);
    }
}

impl Client {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            backend: None,
            runner: canban_exec::system_runner(),
        }
    }

    pub fn with_backend(config: Config, backend: Option<Arc<dyn PtyBackend>>) -> Self {
        Self {
            config,
            backend,
            runner: canban_exec::system_runner(),
        }
    }

    pub fn with_backend_and_runner(
        config: Config,
        backend: Option<Arc<dyn PtyBackend>>,
        runner: Arc<dyn canban_exec::CommandRunner>,
    ) -> Self {
        Self {
            config,
            backend,
            runner,
        }
    }

    pub fn with_runner(mut self, runner: Arc<dyn canban_exec::CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    pub fn runner(&self) -> &Arc<dyn canban_exec::CommandRunner> {
        &self.runner
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let backend = self
            .backend
            .as_ref()
            .context("No PTY backend configured on client")?;
        backend.call(method, params)
    }

    pub fn subscribe(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<BackendSubscription> {
        let backend = self
            .backend
            .as_ref()
            .context("No PTY backend configured on client")?;
        backend.subscribe(wake)
    }

    pub fn status(&self) -> Result<Value> {
        self.call("server.status", json!({}))
    }

    pub fn launch(
        &self,
        argv: Vec<String>,
        cwd: &str,
        env: BTreeMap<String, String>,
        labels: BTreeMap<String, String>,
    ) -> Result<Value> {
        self.launch_with_policy(argv, cwd, env, labels, LocalEnvPolicy::MinimalPathOnly)
    }

    pub fn launch_with_policy(
        &self,
        argv: Vec<String>,
        cwd: &str,
        env: BTreeMap<String, String>,
        labels: BTreeMap<String, String>,
        env_policy: LocalEnvPolicy,
    ) -> Result<Value> {
        self.launch_with_policy_and_unset(argv, cwd, env, labels, env_policy, &BTreeSet::new())
    }

    pub fn launch_with_policy_and_unset(
        &self,
        argv: Vec<String>,
        cwd: &str,
        env: BTreeMap<String, String>,
        labels: BTreeMap<String, String>,
        env_policy: LocalEnvPolicy,
        unset_keys: &BTreeSet<String>,
    ) -> Result<Value> {
        self.launch_with_policy_unset_and_size(argv, cwd, env, labels, env_policy, unset_keys, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn launch_with_policy_unset_and_size(
        &self,
        argv: Vec<String>,
        cwd: &str,
        env: BTreeMap<String, String>,
        labels: BTreeMap<String, String>,
        env_policy: LocalEnvPolicy,
        unset_keys: &BTreeSet<String>,
        size: Option<TerminalSize>,
    ) -> Result<Value> {
        self.launch_with_policy_unset_size_and_runner(
            argv,
            cwd,
            env,
            labels,
            env_policy,
            unset_keys,
            size,
            self.runner.as_ref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn launch_with_policy_unset_size_and_runner(
        &self,
        argv: Vec<String>,
        cwd: &str,
        mut env: BTreeMap<String, String>,
        labels: BTreeMap<String, String>,
        env_policy: LocalEnvPolicy,
        unset_keys: &BTreeSet<String>,
        size: Option<TerminalSize>,
        runner: &dyn canban_exec::CommandRunner,
    ) -> Result<Value> {
        ensure!(!argv.is_empty(), "Agent profile has no launch command");
        merge_default_terminal_env(&mut env, &self.config.hc_env);
        merge_local_env_with_policy_with_runner(&mut env, &self.config.hc_env, env_policy, runner);
        for k in unset_keys {
            env.remove(k);
        }
        let mut p = json!({
            "argv": argv,
            "cwd": cwd,
            "env": env,
            "labels": labels,
            "no_parent": true,
            "no_notify": true,
            "outlive_parent": true,
            "wait": false,
        });
        if !unset_keys.is_empty() {
            p["unset_env"] = json!(unset_keys.iter().collect::<Vec<_>>());
        }
        if let Some(sz) = size {
            p["size"] = json!({ "cols": sz.cols, "rows": sz.rows });
        }
        self.call("terminal.run", p)
    }

    pub fn terminals(&self) -> Result<Value> {
        self.call("terminal.list", json!({"all": true}))
    }

    pub fn get(&self, terminal: &str) -> Result<Value> {
        self.call("terminal.get", json!({"terminal": terminal}))
    }

    pub fn read(&self, terminal: &str) -> Result<Value> {
        self.call("terminal.read", json!({"terminal": terminal, "lines": 160}))
    }

    pub fn read_screen(&self, terminal: &str) -> Result<Value> {
        self.call("terminal.read", json!({"terminal": terminal, "lines": 0}))
    }
}

pub mod activity;
pub mod local_pty;
pub mod stream;
pub mod transport;

pub use canban_exec::host;
pub use canban_exec::shell_env;
pub use local_pty::LocalPtyBackend;

pub use shell_env::{
    LocalEnvPolicy, ShellEnvSnapshot, apply_local_path_env_to_command,
    invalidate_local_shell_env_cache, invalidate_local_shell_path_cache, is_denied_shell_env_key,
    local_merged_path_string, local_search_paths, local_shell_env_snapshot,
    merge_local_env_with_policy, merge_local_path_env, merge_shell_env_snapshot,
    probe_shell_env_with, probe_shell_path_with, probe_shell_snapshot_with,
    refresh_local_shell_env, refresh_local_shell_path_if_stale,
};
