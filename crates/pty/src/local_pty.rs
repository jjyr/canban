//! Pure-Rust in-process Unix PTY manager backed by `libc::openpty`.
//!
//! Spawns each terminal in its own session (`setsid`) and controlling terminal (`TIOCSCTTY`),
//! enforces `FD_CLOEXEC` hygiene on all master/slave descriptors, maintains a bounded 2 MiB
//! scrollback ring buffer per PTY, broadcasts live output to attached viewers, tracks
//! `working` / `idle` / `done` / `error` activity, and reaps child processes via `waitpid`.

use crate::{
    BackendSubscription, PtyBackend, TerminalSize,
    activity::Activity,
    merge_default_terminal_env,
    stream::{Attachment, DisplayFacts, Event, LocalPtyInput},
};
use anyhow::{Context, Result, bail, ensure};
use canban_types::Clock;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Child, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TrySendError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Maximum buffered scrollback bytes retained per PTY (2 MiB).
const MAX_SCROLLBACK_BYTES: usize = 2 * 1024 * 1024;
/// Quiet period after last PTY output before transitioning `working` -> `idle`.
const IDLE_QUIET_MS: u64 = 2_000;
/// Periodic foreground process & cwd poll interval while live PTY sessions exist.
const FOREGROUND_POLL_INTERVAL_MS: u64 = 80;
/// Minimum interval between output-driven wakeups of the foreground watcher.
const FOREGROUND_OUTPUT_WAKE_MIN_MS: u64 = 50;
/// Bounded control-plane subscriber queue capacity.
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 256;
/// Bounded per-viewer stream event channel capacity.
const VIEWER_CHANNEL_CAPACITY: usize = 64;
/// Maximum bytes per replayed scrollback chunk on attach.
const REPLAY_CHUNK_BYTES: usize = 64 * 1024;
/// Default terminal dimensions when not specified by caller.
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

#[derive(Default)]
struct ScrollbackRing {
    chunks: VecDeque<Vec<u8>>,
    total_bytes: usize,
}

impl ScrollbackRing {
    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= MAX_SCROLLBACK_BYTES {
            self.chunks.clear();
            let start = data.len() - MAX_SCROLLBACK_BYTES;
            self.chunks.push_back(data[start..].to_vec());
            self.total_bytes = MAX_SCROLLBACK_BYTES;
            return;
        }
        self.chunks.push_back(data.to_vec());
        self.total_bytes += data.len();
        while self.total_bytes > MAX_SCROLLBACK_BYTES {
            let excess = self.total_bytes - MAX_SCROLLBACK_BYTES;
            if let Some(front) = self.chunks.front_mut() {
                if front.len() <= excess {
                    self.total_bytes -= front.len();
                    self.chunks.pop_front();
                } else {
                    front.drain(..excess);
                    self.total_bytes -= excess;
                }
            } else {
                self.total_bytes = 0;
                break;
            }
        }
    }

    fn snapshot_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_bytes);
        for chunk in &self.chunks {
            out.extend_from_slice(chunk);
        }
        out
    }

    fn read_lines(&self, requested_lines: usize, screen_rows: u16) -> (String, Vec<String>) {
        let raw = self.snapshot_bytes();
        if raw.is_empty() {
            return (String::new(), Vec::new());
        }
        let lossy = String::from_utf8_lossy(&raw);
        let all: Vec<String> = lossy.lines().map(str::to_owned).collect();
        let take = if requested_lines == 0 {
            usize::from(screen_rows.max(1))
        } else {
            requested_lines
        };
        let skip = all.len().saturating_sub(take);
        let slice = all[skip..].to_vec();
        let joined = slice.join("\n");
        (joined, slice)
    }
}

struct ViewerEntry {
    id: u64,
    tx: mpsc::SyncSender<Event>,
}

struct PtyMeta {
    state: String,
    status_state: String,
    status_ms: u64,
    cwd: String,
    cols: u16,
    rows: u16,
    labels: BTreeMap<String, String>,
    foreground: Option<Value>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    reason: Option<String>,
    finished_ms: Option<u64>,
    turn: u64,
    scrollback: ScrollbackRing,
    viewers: Vec<ViewerEntry>,
    next_viewer_id: u64,
}

struct PtySession {
    address: String,
    pid: u32,
    pgid: libc::pid_t,
    master_writer: Mutex<File>,
    child: Mutex<Option<Child>>,
    killed: AtomicBool,
    meta: Mutex<PtyMeta>,
}

impl PtySession {
    fn to_record_json(&self) -> Value {
        let m = self.meta.lock().unwrap();
        let mut rec = json!({
            "address": self.address,
            "state": m.state,
            "cwd": m.cwd,
            "cols": m.cols,
            "rows": m.rows,
            "pid": self.pid,
            "turn": m.turn,
            "status": { "state": m.status_state },
            "status_ms": m.status_ms,
            "labels": m.labels,
        });
        if let Some(fg) = &m.foreground {
            rec["foreground"] = fg.clone();
        }
        if let Some(code) = m.exit_code {
            rec["exit_code"] = json!(code);
        }
        if let Some(sig) = m.signal {
            rec["signal"] = json!(sig);
        }
        if let Some(reason) = &m.reason {
            rec["reason"] = json!(reason);
        }
        if let Some(finished_ms) = m.finished_ms {
            rec["finished_ms"] = json!(finished_ms);
        }
        rec
    }

    fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let mut w = self.master_writer.lock().unwrap();
        w.write_all(data)?;
        w.flush()?;
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(u16, u16)> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        {
            let w = self.master_writer.lock().unwrap();
            set_winsize(w.as_raw_fd(), cols, rows)?;
        }
        let mut m = self.meta.lock().unwrap();
        m.cols = cols;
        m.rows = rows;
        m.viewers.retain(|v| {
            !matches!(
                v.tx.try_send(Event::Resize(cols, rows)),
                Err(TrySendError::Disconnected(_))
            )
        });
        Ok((cols, rows))
    }

    fn signal_process_group(&self, sig: libc::c_int) {
        if self.pgid <= 1 {
            return;
        }
        // SAFETY: `self.pgid > 1` is a valid positive pid/pgid created via `setsid()` in the child.
        let rc = unsafe { libc::kill(-self.pgid, sig) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                // Fallback to direct pid if the process group already changed.
                unsafe {
                    libc::kill(self.pgid, sig);
                }
            }
        }
    }

    fn signal_if_alive(&self, sig: libc::c_int) -> bool {
        let child_guard = self.child.lock().unwrap();
        if child_guard.is_some() {
            self.signal_process_group(sig);
            true
        } else {
            false
        }
    }

    fn try_reap(&self, inner: &BackendInner) -> bool {
        let status = {
            let mut child_guard = self.child.lock().unwrap();
            let Some(child) = child_guard.as_mut() else {
                return true;
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    *child_guard = None;
                    Some(status)
                }
                Ok(None) => None,
                Err(_) => {
                    *child_guard = None;
                    None
                }
            }
        };
        if let Some(status) = status {
            self.finish_with_status(inner, Some(status));
            true
        } else {
            false
        }
    }

    fn reap_blocking(&self, inner: &BackendInner) {
        let status = {
            let mut child_guard = self.child.lock().unwrap();
            let Some(mut child) = child_guard.take() else {
                return;
            };
            child.wait().ok()
        };
        self.finish_with_status(inner, status);
    }

    fn finish_with_status(&self, inner: &BackendInner, status: Option<ExitStatus>) {
        let now_ms = inner.clock.now_ms();
        let killed = self.killed.load(Ordering::SeqCst);
        let exit_code = status.and_then(|s| s.code());
        let signal = status.and_then(|s| s.signal());
        let reason = if killed {
            "killed".to_owned()
        } else if signal.is_some() {
            "signaled".to_owned()
        } else {
            "exited".to_owned()
        };
        let final_status_state = if exit_code == Some(0) && !killed {
            "done"
        } else {
            "error"
        };

        let closed_payload = json!({
            "exit_code": exit_code,
            "signal": signal,
            "reason": reason,
            "finished_ms": now_ms,
        });

        let should_emit = {
            let mut m = self.meta.lock().unwrap();
            if m.state == "finished" {
                false
            } else {
                m.state = "finished".to_owned();
                m.status_state = final_status_state.to_owned();
                m.status_ms = now_ms;
                m.foreground = None;
                m.exit_code = exit_code;
                m.signal = signal;
                m.reason = Some(reason.clone());
                m.finished_ms = Some(now_ms);
                let viewers = std::mem::take(&mut m.viewers);
                for v in viewers {
                    let _ = v.tx.try_send(Event::Closed(closed_payload.clone()));
                }
                true
            }
        };

        if should_emit {
            inner.emit_event(
                "finished",
                &self.address,
                json!({
                    "exit_code": exit_code,
                    "signal": signal,
                    "reason": reason,
                    "finished_ms": now_ms,
                    "status": { "state": final_status_state },
                }),
            );
        }
    }

    fn poll_foreground(&self, inner: &BackendInner) {
        if inner.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let fg_pgrp = {
            let w = self.master_writer.lock().unwrap();
            foreground_pgrp(w.as_raw_fd()).unwrap_or(self.pgid)
        };
        let Some(info) = observe_foreground(fg_pgrp, self.pid, self.pgid) else {
            return;
        };
        let fg_val = info.to_json();
        let changed = {
            let mut m = self.meta.lock().unwrap();
            if m.state != "live" || m.foreground.as_ref() == Some(&fg_val) {
                false
            } else {
                m.foreground = Some(fg_val.clone());
                if !info.cwd.is_empty() {
                    m.cwd = info.cwd;
                }
                true
            }
        };
        if changed && !inner.shutting_down.load(Ordering::SeqCst) {
            inner.emit_event("foreground", &self.address, fg_val);
        }
    }
}

struct LocalSessionInput {
    session: Arc<PtySession>,
    inner: Weak<BackendInner>,
}

impl LocalPtyInput for LocalSessionInput {
    fn write_input(&self, data: &[u8]) -> Result<()> {
        self.session.write_bytes(data)?;
        if let Some(inner) = self.inner.upgrade() {
            inner.wake_foreground_watcher();
        }
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.session.resize(cols, rows)?;
        Ok(())
    }
}

struct SubEntry {
    tx: mpsc::SyncSender<Result<Value>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

struct BackendState {
    seq: u64,
    next_term_num: u64,
    terminals: BTreeMap<String, Arc<PtySession>>,
    subscribers: Vec<SubEntry>,
}

struct BackendInner {
    core_id: String,
    clock: Arc<dyn Clock>,
    shutting_down: AtomicBool,
    state: Mutex<BackendState>,
    fg_wake: (Mutex<bool>, Condvar),
}

impl BackendInner {
    fn wake_foreground_watcher(&self) {
        let (lock, cvar) = &self.fg_wake;
        let mut woken = lock.lock().unwrap();
        *woken = true;
        cvar.notify_all();
    }

    fn emit_event(&self, kind: &str, terminal: &str, data: Value) {
        let mut st = self.state.lock().unwrap();
        st.seq += 1;
        let seq = st.seq;
        let event = json!({
            "method": "event",
            "params": {
                "seq": seq,
                "type": kind,
                "terminal": terminal,
                "data": data,
            }
        });
        st.subscribers.retain(|sub| {
            let keep = match sub.tx.try_send(Ok(event.clone())) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => false,
                Err(TrySendError::Disconnected(_)) => false,
            };
            if keep {
                (sub.wake)();
            }
            keep
        });
    }
}

/// Self-contained in-process Unix PTY backend implementing [`PtyBackend`].
pub struct LocalPtyBackend {
    inner: Arc<BackendInner>,
    fg_watcher: Mutex<Option<JoinHandle<()>>>,
}

impl LocalPtyBackend {
    /// Creates a new `LocalPtyBackend` with the given core identity and system clock.
    pub fn new(core_id: impl Into<String>) -> Arc<Self> {
        Self::with_clock(core_id, canban_types::system_clock())
    }

    /// Creates a new `LocalPtyBackend` with an explicit [`Clock`].
    pub fn with_clock(core_id: impl Into<String>, clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(BackendInner {
                core_id: core_id.into(),
                clock,
                shutting_down: AtomicBool::new(false),
                state: Mutex::new(BackendState {
                    seq: 1,
                    next_term_num: 1,
                    terminals: BTreeMap::new(),
                    subscribers: Vec::new(),
                }),
                fg_wake: (Mutex::new(false), Condvar::new()),
            }),
            fg_watcher: Mutex::new(None),
        })
    }

    fn ensure_foreground_watcher(&self) {
        let mut guard = self.fg_watcher.lock().unwrap();
        if guard.is_some() || self.inner.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let inner_weak = Arc::downgrade(&self.inner);
        if let Ok(handle) = std::thread::Builder::new()
            .name("pty-fg-watcher".to_owned())
            .spawn(move || foreground_watcher_loop(inner_weak))
        {
            *guard = Some(handle);
        }
    }

    pub fn core_id(&self) -> &str {
        &self.inner.core_id
    }

    fn get_session(&self, addr: &str) -> Result<Arc<PtySession>> {
        self.inner
            .state
            .lock()
            .unwrap()
            .terminals
            .get(addr)
            .cloned()
            .with_context(|| format!("Terminal {addr} not found"))
    }

    fn run_terminal(&self, params: Value) -> Result<Value> {
        let argv: Vec<String> = params["argv"]
            .as_array()
            .context("terminal.run: Missing argv")?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .context("terminal.run: Non-string argv element")
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(!argv.is_empty(), "terminal.run: Empty argv");

        let cwd = params["cwd"].as_str().unwrap_or("/").to_owned();
        ensure!(
            Path::new(&cwd).is_dir(),
            "terminal.run: Working directory does not exist: {cwd}"
        );

        let mut env_map: BTreeMap<String, String> = BTreeMap::new();
        if let Some(obj) = params.get("env").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    env_map.insert(k.clone(), s.to_owned());
                }
            }
        }
        merge_default_terminal_env(&mut env_map, &BTreeMap::new());

        let unset_env: Vec<String> = params
            .get("unset_env")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        for key in &unset_env {
            env_map.remove(key);
        }

        let mut labels: BTreeMap<String, String> = BTreeMap::new();
        if let Some(obj) = params.get("labels").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    labels.insert(k.clone(), s.to_owned());
                }
            }
        }

        let (cols, rows) = parse_size(&params["size"]);
        let (master_fd, slave_fd) = open_pty_pair(cols, rows)?;

        let slave_in = slave_fd
            .try_clone()
            .context("Failed to dup slave PTY for stdin")?;
        let slave_out = slave_fd
            .try_clone()
            .context("Failed to dup slave PTY for stdout")?;
        let slave_err = slave_fd
            .try_clone()
            .context("Failed to dup slave PTY for stderr")?;

        let program = if !argv[0].contains('/') {
            canban_exec::find_executable(&argv[0], &env_map)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| argv[0].clone())
        } else {
            argv[0].clone()
        };

        let mut cmd = canban_exec::raw_command(&program);
        cmd.args(&argv[1..]);
        cmd.current_dir(&cwd);
        canban_exec::strip_herdr_terminal_scope_env(&mut cmd);
        for key in &unset_env {
            cmd.env_remove(key);
        }
        cmd.envs(&env_map);
        cmd.stdin(Stdio::from(slave_in));
        cmd.stdout(Stdio::from(slave_out));
        cmd.stderr(Stdio::from(slave_err));

        // SAFETY: `pre_exec` only calls async-signal-safe `setsid` and `ioctl(0, TIOCSCTTY, 0)`.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn PTY process `{}`", argv[0]))?;
        // Drop parent's copy of slave FD immediately so master receives EOF/EIO when child exits.
        drop(slave_fd);

        let pid = child.id();
        let pgid = pid as libc::pid_t;
        let master_read_fd = master_fd
            .try_clone()
            .context("Failed to clone master PTY FD for reader")?;
        let master_reader = File::from(master_read_fd);
        let master_writer = File::from(master_fd);

        let now_ms = self.inner.clock.now_ms();
        let addr = {
            let mut st = self.inner.state.lock().unwrap();
            let num = st.next_term_num;
            st.next_term_num += 1;
            format!("pty-{num}")
        };

        let session = Arc::new(PtySession {
            address: addr.clone(),
            pid,
            pgid,
            master_writer: Mutex::new(master_writer),
            child: Mutex::new(Some(child)),
            killed: AtomicBool::new(false),
            meta: Mutex::new(PtyMeta {
                state: "live".to_owned(),
                status_state: "working".to_owned(),
                status_ms: now_ms,
                cwd,
                cols,
                rows,
                labels,
                foreground: None,
                exit_code: None,
                signal: None,
                reason: None,
                finished_ms: None,
                turn: 1,
                scrollback: ScrollbackRing::default(),
                viewers: Vec::new(),
                next_viewer_id: 1,
            }),
        });

        let record = session.to_record_json();
        {
            let mut st = self.inner.state.lock().unwrap();
            st.terminals.insert(addr.clone(), session.clone());
        }

        if let Err(err) =
            spawn_reader_thread(Arc::downgrade(&self.inner), session.clone(), master_reader)
        {
            self.inner.state.lock().unwrap().terminals.remove(&addr);
            self.kill_session(&session);
            return Err(err);
        }

        self.inner
            .emit_event("created", &addr, json!({ "record": record }));
        self.ensure_foreground_watcher();
        self.inner.wake_foreground_watcher();

        let mut resp = record;
        resp["terminal"] = json!(addr);
        resp["core_id"] = json!(self.inner.core_id);
        Ok(resp)
    }

    fn kill_session(&self, session: &Arc<PtySession>) {
        session.killed.store(true, Ordering::SeqCst);
        if session.try_reap(&self.inner) {
            return;
        }
        if !session.signal_if_alive(libc::SIGTERM) {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if session.try_reap(&self.inner) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !session.signal_if_alive(libc::SIGKILL) {
            return;
        }
        let kill_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < kill_deadline {
            if session.try_reap(&self.inner) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = session.try_reap(&self.inner);
    }
}

impl Drop for LocalPtyBackend {
    fn drop(&mut self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        self.inner.wake_foreground_watcher();
        if let Some(handle) = self.fg_watcher.lock().unwrap().take() {
            let _ = handle.join();
        }
        let sessions: Vec<Arc<PtySession>> = {
            let mut st = self.inner.state.lock().unwrap();
            st.subscribers.clear();
            st.terminals.values().cloned().collect()
        };
        for session in sessions {
            session.meta.lock().unwrap().viewers.clear();
            self.kill_session(&session);
        }
    }
}

impl PtyBackend for LocalPtyBackend {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        match method {
            "server.status" | "status" => Ok(json!({
                "core": { "id": self.inner.core_id },
                "ready": true,
            })),
            "templates.list" => Ok(json!({ "templates": [] })),
            "terminal.run" => self.run_terminal(params),
            "terminal.list" => {
                let sessions: Vec<Arc<PtySession>> = self
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .terminals
                    .values()
                    .cloned()
                    .collect();
                let terminals: Vec<Value> = sessions.iter().map(|s| s.to_record_json()).collect();
                Ok(json!({ "terminals": terminals }))
            }
            "terminal.get" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.get: Missing terminal")?;
                let session = self.get_session(addr)?;
                Ok(session.to_record_json())
            }
            "terminal.read" | "terminal.read_screen" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.read: Missing terminal")?;
                let session = self.get_session(addr)?;
                let requested_lines = if method == "terminal.read_screen" {
                    0
                } else {
                    params["lines"].as_u64().unwrap_or(0) as usize
                };
                let m = session.meta.lock().unwrap();
                let (text, lines) = m.scrollback.read_lines(requested_lines, m.rows);
                Ok(json!({ "text": text, "lines": lines }))
            }
            "terminal.send" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.send: Missing terminal")?;
                let text = params["text"].as_str().unwrap_or("");
                let session = self.get_session(addr)?;
                if let Some(expected) = params.get("if").and_then(Value::as_str) {
                    let actual = session.meta.lock().unwrap().status_state.clone();
                    if actual != expected {
                        bail!(
                            "{{\"kind\":\"status_mismatch\",\"expected\":\"{expected}\",\"actual\":\"{actual}\"}}"
                        );
                    }
                }
                session.write_bytes(text.as_bytes())?;
                self.inner.wake_foreground_watcher();
                Ok(json!({ "sent": true }))
            }
            "terminal.interrupt" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.interrupt: Missing terminal")?;
                let session = self.get_session(addr)?;
                let interrupted = session.signal_if_alive(libc::SIGINT);
                Ok(json!({ "interrupted": interrupted }))
            }
            "terminal.kill" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.kill: Missing terminal")?;
                if let Ok(session) = self.get_session(addr) {
                    self.kill_session(&session);
                }
                Ok(json!({ "killed": true }))
            }
            "terminal.resize" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.resize: Missing terminal")?;
                let cols = params["cols"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .context("terminal.resize: Missing or invalid cols")?;
                let rows = params["rows"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .context("terminal.resize: Missing or invalid rows")?;
                let session = self.get_session(addr)?;
                let (cols, rows) = session.resize(cols, rows)?;
                Ok(json!({ "cols": cols, "rows": rows }))
            }
            "terminal.delete" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.delete: Missing terminal")?;
                let removed = self.inner.state.lock().unwrap().terminals.remove(addr);
                if let Some(session) = removed {
                    self.kill_session(&session);
                    self.inner.emit_event("removed", addr, json!({}));
                }
                Ok(json!({ "deleted": true }))
            }
            "terminal.keys" => {
                let addr = params["terminal"]
                    .as_str()
                    .context("terminal.keys: Missing terminal")?;
                let session = self.get_session(addr)?;
                let keys = params["keys"].as_array().cloned().unwrap_or_default();
                let mut bytes = Vec::new();
                for k in &keys {
                    if let Some(name) = k.as_str() {
                        encode_key_name(name, &mut bytes);
                    }
                }
                if !bytes.is_empty() {
                    session.write_bytes(&bytes)?;
                    self.inner.wake_foreground_watcher();
                }
                let m = session.meta.lock().unwrap();
                Ok(json!({ "status": { "state": m.status_state }, "turn": m.turn }))
            }
            other => bail!("LocalPtyBackend unsupported method: {other}"),
        }
    }

    fn subscribe(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<BackendSubscription> {
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAPACITY);
        let (seq, sessions) = {
            let mut st = self.inner.state.lock().unwrap();
            st.subscribers.push(SubEntry { tx, wake });
            let sessions: Vec<Arc<PtySession>> = st.terminals.values().cloned().collect();
            (st.seq, sessions)
        };
        let terminals: Vec<Value> = sessions.iter().map(|s| s.to_record_json()).collect();
        let snapshot = json!({
            "seq": seq,
            "terminals": terminals,
        });
        Ok(BackendSubscription {
            core: self.inner.core_id.clone(),
            snapshot,
            receiver: rx,
        })
    }

    fn activity(&self, core: &str, terminal: &str) -> Activity {
        crate::activity::get(core, terminal)
    }

    fn attach(
        &self,
        terminal: &str,
        cols: u16,
        rows: u16,
        _display: Option<&DisplayFacts>,
    ) -> Result<Attachment> {
        let session = self.get_session(terminal)?;

        let (viewer_id, prior_size, finished_payload, rx) = {
            let mut m = session.meta.lock().unwrap();
            let id = m.next_viewer_id;
            m.next_viewer_id += 1;
            let prior = (m.cols, m.rows);
            let replay = m.scrollback.snapshot_bytes();
            let replay_chunks = if replay.is_empty() {
                0
            } else {
                replay.len().div_ceil(REPLAY_CHUNK_BYTES)
            };
            let (tx, rx) = mpsc::sync_channel(VIEWER_CHANNEL_CAPACITY + replay_chunks + 1);
            if !replay.is_empty() {
                for chunk in replay.chunks(REPLAY_CHUNK_BYTES) {
                    if tx.try_send(Event::Data(chunk.to_vec())).is_err() {
                        break;
                    }
                }
            }
            let finished = if m.state == "finished" {
                let payload = json!({
                    "exit_code": m.exit_code,
                    "signal": m.signal,
                    "reason": m.reason,
                    "finished_ms": m.finished_ms,
                });
                let _ = tx.try_send(Event::Closed(payload.clone()));
                Some(payload)
            } else {
                m.viewers.push(ViewerEntry { id, tx });
                None
            };
            (id, prior, finished, rx)
        };

        let resized_on_attach = prior_size != (cols, rows);
        if resized_on_attach && finished_payload.is_none() {
            let _ = session.resize(cols, rows);
        }

        let detach_session = session.clone();
        let detach: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let mut m = detach_session.meta.lock().unwrap();
            m.viewers.retain(|v| v.id != viewer_id);
        });

        let sink: Arc<dyn LocalPtyInput> = Arc::new(LocalSessionInput {
            session,
            inner: Arc::downgrade(&self.inner),
        });
        Ok(Attachment::from_local(
            sink,
            rx,
            detach,
            Some(prior_size),
            resized_on_attach,
        ))
    }
}

fn spawn_reader_thread(
    inner_weak: Weak<BackendInner>,
    session: Arc<PtySession>,
    mut master_reader: File,
) -> Result<()> {
    let thread_name = format!("pty-reader-{}", session.address);
    std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let fd = master_reader.as_raw_fd();
            let mut buf = [0u8; 8192];
            let mut last_output_at = Instant::now();
            let mut last_reap_check = Instant::now();
            let mut last_fg_wake =
                Instant::now() - Duration::from_millis(FOREGROUND_OUTPUT_WAKE_MIN_MS);

            loop {
                let Some(inner) = inner_weak.upgrade() else {
                    break;
                };
                if inner.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                let is_working = session.meta.lock().unwrap().status_state == "working";
                drop(inner);
                let timeout_ms: libc::c_int = if is_working { 500 } else { 2000 };
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };

                // SAFETY: `pfd` points to a valid `pollfd` struct with an open descriptor owned by `master_reader`.
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }

                let Some(inner) = inner_weak.upgrade() else {
                    break;
                };
                if inner.shutting_down.load(Ordering::SeqCst) {
                    break;
                }

                if rc == 0 {
                    // Poll timeout: check working -> idle transition and non-blocking child exit.
                    if is_working
                        && last_output_at.elapsed() >= Duration::from_millis(IDLE_QUIET_MS)
                    {
                        let now_ms = inner.clock.now_ms();
                        let transitioned = {
                            let mut m = session.meta.lock().unwrap();
                            if m.state == "live" && m.status_state == "working" {
                                m.status_state = "idle".to_owned();
                                m.status_ms = now_ms;
                                true
                            } else {
                                false
                            }
                        };
                        if transitioned {
                            inner.emit_event(
                                "status",
                                &session.address,
                                json!({ "status": { "state": "idle" } }),
                            );
                        }
                    }
                    last_reap_check = Instant::now();
                    if session.try_reap(&inner) {
                        break;
                    }
                    continue;
                }

                if pfd.revents & libc::POLLIN != 0 {
                    match master_reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let chunk = &buf[..n];
                            last_output_at = Instant::now();
                            let now_ms = inner.clock.now_ms();
                            let became_working = {
                                let mut m = session.meta.lock().unwrap();
                                m.scrollback.push(chunk);
                                let data_vec = chunk.to_vec();
                                m.viewers.retain(|v| {
                                    !matches!(
                                        v.tx.try_send(Event::Data(data_vec.clone())),
                                        Err(TrySendError::Disconnected(_))
                                    )
                                });
                                if m.state == "live" && m.status_state != "working" {
                                    m.status_state = "working".to_owned();
                                    m.status_ms = now_ms;
                                    true
                                } else {
                                    false
                                }
                            };
                            if became_working {
                                inner.emit_event(
                                    "status",
                                    &session.address,
                                    json!({ "status": { "state": "working" } }),
                                );
                            }
                            if last_fg_wake.elapsed()
                                >= Duration::from_millis(FOREGROUND_OUTPUT_WAKE_MIN_MS)
                            {
                                last_fg_wake = Instant::now();
                                inner.wake_foreground_watcher();
                            }
                            if last_reap_check.elapsed() >= Duration::from_millis(250) {
                                last_reap_check = Instant::now();
                                if session.try_reap(&inner) {
                                    break;
                                }
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                        Err(_) => break,
                    }
                } else if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    break;
                }
            }

            if let Some(inner) = inner_weak.upgrade() {
                session.reap_blocking(&inner);
            } else if let Some(mut child) = session.child.lock().unwrap().take() {
                let _ = child.wait();
            }
        })
        .context("Failed to spawn PTY reader thread")?;
    Ok(())
}

fn parse_size(size_val: &Value) -> (u16, u16) {
    let cols = size_val["cols"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(DEFAULT_COLS);
    let rows = size_val["rows"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(DEFAULT_ROWS);
    TerminalSize::normalized(cols, rows)
        .map(|s| (s.cols, s.rows))
        .unwrap_or((DEFAULT_COLS, DEFAULT_ROWS))
}

fn set_cloexec(fd: libc::c_int) -> Result<()> {
    // SAFETY: Setting `FD_CLOEXEC` on a valid open file descriptor.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    if rc == -1 {
        return Err(std::io::Error::last_os_error()).context("fcntl(F_SETFD, FD_CLOEXEC) failed");
    }
    Ok(())
}

fn set_winsize(fd: libc::c_int, cols: u16, rows: u16) -> Result<()> {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `ws` is a valid initialized `libc::winsize` passed to `TIOCSWINSZ`.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &ws) };
    if rc == -1 {
        return Err(std::io::Error::last_os_error()).context("ioctl(TIOCSWINSZ) failed");
    }
    Ok(())
}

fn open_pty_pair(cols: u16, rows: u16) -> Result<(OwnedFd, OwnedFd)> {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: Valid pointers for master/slave fds and initialized winsize struct.
    let rc = unsafe {
        #[cfg(target_os = "linux")]
        let winp: *const libc::winsize = &ws;
        #[cfg(not(target_os = "linux"))]
        let mut ws = ws;
        #[cfg(not(target_os = "linux"))]
        let winp: *mut libc::winsize = &mut ws;
        libc::openpty(
            &mut master_raw,
            &mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            winp,
        )
    };
    if rc == -1 {
        return Err(std::io::Error::last_os_error()).context("openpty() failed");
    }
    // SAFETY: `openpty` succeeded and returned newly opened master and slave descriptors.
    let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    set_cloexec(master_fd.as_raw_fd())?;
    set_cloexec(slave_fd.as_raw_fd())?;
    Ok((master_fd, slave_fd))
}

fn encode_key_name(name: &str, out: &mut Vec<u8>) {
    match name.to_ascii_lowercase().as_str() {
        "enter" | "return" => out.push(b'\r'),
        "tab" => out.push(b'\t'),
        "escape" | "esc" => out.push(0x1b),
        "backspace" => out.push(0x7f),
        "space" => out.push(b' '),
        "up" => out.extend_from_slice(b"\x1b[A"),
        "down" => out.extend_from_slice(b"\x1b[B"),
        "right" => out.extend_from_slice(b"\x1b[C"),
        "left" => out.extend_from_slice(b"\x1b[D"),
        "ctrl+c" | "c-c" => out.push(0x03),
        "ctrl+d" | "c-d" => out.push(0x04),
        "ctrl+z" | "c-z" => out.push(0x1a),
        _ => out.extend_from_slice(name.as_bytes()),
    }
}

fn foreground_watcher_loop(inner_weak: Weak<BackendInner>) {
    loop {
        let Some(inner) = inner_weak.upgrade() else {
            break;
        };
        if inner.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        let live_sessions: Vec<Arc<PtySession>> = {
            let st = inner.state.lock().unwrap();
            st.terminals
                .values()
                .filter(|s| s.meta.lock().unwrap().state == "live")
                .cloned()
                .collect()
        };
        for session in &live_sessions {
            if inner.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            session.poll_foreground(&inner);
        }
        let has_live = !live_sessions.is_empty();
        let (lock, cvar) = &inner.fg_wake;
        let mut woken = lock.lock().unwrap();
        if !*woken && !inner.shutting_down.load(Ordering::SeqCst) {
            if has_live {
                let (guard, _) = cvar
                    .wait_timeout(woken, Duration::from_millis(FOREGROUND_POLL_INTERVAL_MS))
                    .unwrap();
                woken = guard;
            } else {
                woken = cvar.wait(woken).unwrap();
            }
        }
        *woken = false;
    }
}

struct ForegroundInfo {
    pid: u32,
    name: String,
    argv: Vec<String>,
    cwd: String,
}

impl ForegroundInfo {
    fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "name": self.name,
            "argv": self.argv,
            "cwd": self.cwd,
        })
    }
}

fn foreground_pgrp(master_fd: libc::c_int) -> Option<libc::pid_t> {
    // SAFETY: `master_fd` is a valid open PTY master file descriptor.
    let pgrp = unsafe { libc::tcgetpgrp(master_fd) };
    if pgrp > 0 { Some(pgrp) } else { None }
}

fn observe_foreground(
    fg_pgrp: libc::pid_t,
    session_pid: u32,
    session_pgid: libc::pid_t,
) -> Option<ForegroundInfo> {
    let root_pid = session_pid as libc::pid_t;
    if fg_pgrp != session_pgid {
        if let Some(info) = inspect_pid(fg_pgrp) {
            return Some(info);
        }
        for pid in list_pgrp_pids(fg_pgrp).into_iter().rev() {
            if let Some(info) = inspect_pid(pid) {
                return Some(info);
            }
        }
        return inspect_pid(root_pid);
    }
    if let Some(child_pid) = find_same_pgrp_child(root_pid, fg_pgrp)
        && let Some(info) = inspect_pid(child_pid)
    {
        return Some(info);
    }
    inspect_pid(root_pid)
}

#[cfg(target_os = "macos")]
fn find_same_pgrp_child(root_pid: libc::pid_t, fg_pgrp: libc::pid_t) -> Option<libc::pid_t> {
    list_pgrp_pids(fg_pgrp)
        .into_iter()
        .filter(|&p| p != root_pid)
        .max()
}

#[cfg(target_os = "macos")]
const PROC_PGRP_ONLY: u32 = 2;

#[cfg(target_os = "macos")]
fn list_pgrp_pids(pgrp: libc::pid_t) -> Vec<libc::pid_t> {
    if pgrp <= 0 {
        return Vec::new();
    }
    // SAFETY: Querying required byte size for `proc_listpids(PROC_PGRP_ONLY, ...)`.
    let bytes_needed =
        unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgrp as u32, std::ptr::null_mut(), 0) };
    if bytes_needed <= 0 {
        return Vec::new();
    }
    let count = (bytes_needed as usize / std::mem::size_of::<libc::pid_t>()) + 8;
    let mut pids = vec![0 as libc::pid_t; count];
    let buf_bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: `pids` is a validly allocated mutable buffer of `buf_bytes` bytes.
    let bytes_filled = unsafe {
        libc::proc_listpids(
            PROC_PGRP_ONLY,
            pgrp as u32,
            pids.as_mut_ptr().cast(),
            buf_bytes,
        )
    };
    if bytes_filled <= 0 {
        return Vec::new();
    }
    let filled = (bytes_filled as usize / std::mem::size_of::<libc::pid_t>()).min(pids.len());
    pids.truncate(filled);
    pids.retain(|&p| p > 0);
    pids
}

#[cfg(target_os = "macos")]
fn read_proc_cwd(pid: libc::pid_t) -> Option<String> {
    let mut vpi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let expected = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: `vpi` is a zeroed `proc_vnodepathinfo` with exact byte size `expected`.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut vpi as *mut libc::proc_vnodepathinfo).cast(),
            expected,
        )
    };
    if rc != expected {
        return None;
    }
    // SAFETY: `vip_path` is a contiguous `[c_char; MAXPATHLEN]` (represented as `[[c_char; 32]; 32]`
    // in `libc`) initialized by `proc_pidinfo`.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            vpi.pvi_cdir.vip_path.as_ptr().cast::<u8>(),
            std::mem::size_of_val(&vpi.pvi_cdir.vip_path),
        )
    };
    let nul_pos = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if nul_pos == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes[..nul_pos]).into_owned())
}

#[cfg(target_os = "macos")]
fn read_proc_path(pid: libc::pid_t) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` has size `PROC_PIDPATHINFO_MAXSIZE` as required by `proc_pidpath`.
    let rc = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if rc <= 0 {
        return None;
    }
    let len = (rc as usize).min(buf.len());
    Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

#[cfg(target_os = "macos")]
fn read_proc_argv(pid: libc::pid_t) -> Vec<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: Querying required buffer size for `KERN_PROCARGS2` with a valid 3-element MIB.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < std::mem::size_of::<libc::c_int>() {
        return Vec::new();
    }
    let cap = size.min(1024 * 1024);
    let mut buf = vec![0u8; cap];
    let mut out_len = cap;
    // SAFETY: Reading `KERN_PROCARGS2` into a validly sized mutable buffer.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut out_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || out_len < std::mem::size_of::<libc::c_int>() {
        return Vec::new();
    }
    parse_kern_procargs2(&buf[..out_len])
}

#[cfg(target_os = "macos")]
fn parse_kern_procargs2(buf: &[u8]) -> Vec<String> {
    if buf.len() < 4 {
        return Vec::new();
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if argc <= 0 {
        return Vec::new();
    }
    let mut pos = 4;
    // Skip `exec_path` up to its terminating NUL.
    while pos < buf.len() && buf[pos] != 0 {
        pos += 1;
    }
    // Skip one or more NUL padding bytes before `argv[0]`.
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }
    let mut argv = Vec::with_capacity((argc as usize).min(64));
    for _ in 0..argc {
        if pos >= buf.len() {
            break;
        }
        let start = pos;
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        argv.push(String::from_utf8_lossy(&buf[start..pos]).into_owned());
        if pos < buf.len() {
            pos += 1;
        }
    }
    argv
}

#[cfg(target_os = "macos")]
fn inspect_pid(pid: libc::pid_t) -> Option<ForegroundInfo> {
    if pid <= 0 {
        return None;
    }
    let path = read_proc_path(pid);
    let cwd = read_proc_cwd(pid);
    let argv = read_proc_argv(pid);
    if path.is_none() && cwd.is_none() && argv.is_empty() {
        return None;
    }
    let name = path
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .or_else(|| {
            argv.first().and_then(|a| {
                Path::new(a)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
        })
        .unwrap_or_default();
    Some(ForegroundInfo {
        pid: pid as u32,
        name,
        argv,
        cwd: cwd.unwrap_or_default(),
    })
}

#[cfg(target_os = "linux")]
fn read_proc_pgrp(pid: libc::pid_t) -> Option<libc::pid_t> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 2..)?;
    rest.split_whitespace().nth(2)?.parse::<libc::pid_t>().ok()
}

#[cfg(target_os = "linux")]
fn find_same_pgrp_child(root_pid: libc::pid_t, fg_pgrp: libc::pid_t) -> Option<libc::pid_t> {
    let children =
        std::fs::read_to_string(format!("/proc/{root_pid}/task/{root_pid}/children")).ok()?;
    children
        .split_whitespace()
        .filter_map(|tok| tok.parse::<libc::pid_t>().ok())
        .filter(|&pid| pid != root_pid && read_proc_pgrp(pid) == Some(fg_pgrp))
        .max()
}

#[cfg(target_os = "linux")]
fn list_pgrp_pids(pgrp: libc::pid_t) -> Vec<libc::pid_t> {
    if pgrp <= 0 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<libc::pid_t>() else {
            continue;
        };
        if read_proc_pgrp(pid) == Some(pgrp) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

#[cfg(target_os = "linux")]
fn inspect_pid(pid: libc::pid_t) -> Option<ForegroundInfo> {
    if pid <= 0 {
        return None;
    }
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let argv: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|raw| {
            let trimmed = raw.strip_suffix(&[0]).unwrap_or(&raw);
            if trimmed.is_empty() {
                Vec::new()
            } else {
                trimmed
                    .split(|&b| b == 0)
                    .map(|part| String::from_utf8_lossy(part).into_owned())
                    .collect()
            }
        })
        .unwrap_or_default();
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if cwd.is_none() && argv.is_empty() && comm.is_none() {
        return None;
    }
    let name = comm
        .or_else(|| {
            argv.first().and_then(|a| {
                Path::new(a)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
        })
        .unwrap_or_default();
    Some(ForegroundInfo {
        pid: pid as u32,
        name,
        argv,
        cwd: cwd.unwrap_or_default(),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn find_same_pgrp_child(_root_pid: libc::pid_t, _fg_pgrp: libc::pid_t) -> Option<libc::pid_t> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn list_pgrp_pids(_pgrp: libc::pid_t) -> Vec<libc::pid_t> {
    Vec::new()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn inspect_pid(_pid: libc::pid_t) -> Option<ForegroundInfo> {
    None
}
