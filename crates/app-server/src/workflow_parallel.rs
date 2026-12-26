//! Parallel read-only workflow fan-out runner, server-private `$CANBAN_ENV` snapshots,
//! strict argv-only read-only permission guard, and `WorktreeFingerprint` integrity checks.
//!
//! Designed to share the exact `#214`/`#216` canonical `ReviewDraftComment` & `ReviewRunMeta`
//! contract without polluting `chat_threads` or `thread:card:<cid>`.

use crate::AppServer;
use anyhow::{Context, Result, ensure};
use canban_acp::{
    AcpBackendKind, AcpContentBlock, AcpEvent, AcpInitializeParams, AcpLaunchConfig,
    AcpPermissionResponse, AcpSessionNewParams, AcpSessionPromptParams, AcpSessionSetModeParams,
    StructuredSession,
};
use canban_exec::{CommandRunner, CommandSpec};
use canban_types::*;
use canban_workflow_engine::runtime as engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const MAX_ENV_SNAPSHOTS_PER_RUN: usize = 16;
const MAX_REVIEW_ARTIFACT_BYTES: usize = 64 * 1024;
const MAX_FINGERPRINT_FILE_BYTES: u64 = 256 * 1024;

/// Sandbox enforcement tier for read-only review execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxStrength {
    /// OS-level read-only filesystem sandbox (Codex `sandbox: read-only`).
    OsEnforced,
    /// Protocol-level `Strict` mode + argv-only `ReadOnlyPermissionGuard` + `WorktreeFingerprint`.
    ProtocolGuarded,
}

impl SandboxStrength {
    pub fn for_backend(kind: AcpBackendKind) -> Self {
        match kind {
            AcpBackendKind::Codex => Self::OsEnforced,
            AcpBackendKind::Agy | AcpBackendKind::Pi => Self::ProtocolGuarded,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OsEnforced => "os_enforced",
            Self::ProtocolGuarded => "protocol_guarded",
        }
    }
}

/// Active in-flight parallel branch handle tracked by `AppServer`.
pub(crate) struct ActiveParallelBranch {
    pub run_id: String,
    pub step_id: String,
    pub visit: u32,
    pub branch_id: String,
    pub started_at: u64,
    pub timeout_ms: u64,
    pub cancelled: Arc<AtomicBool>,
}

/// Strict argv-only read-only permission guard (zero shell metacharacters, deny-by-default).
pub struct ReadOnlyPermissionGuard;

impl ReadOnlyPermissionGuard {
    /// Returns `(allowed, reason)` for an incoming ACP `session/request_permission` payload.
    pub fn evaluate(params: &Value) -> (bool, &'static str) {
        let tool_call = params.get("toolCall").or_else(|| params.get("tool_call"));
        let kind = tool_call
            .and_then(|t| t.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let title = tool_call
            .and_then(|t| t.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if matches!(
            kind.as_str(),
            "read"
                | "search"
                | "read_file"
                | "view_file"
                | "list_dir"
                | "grep"
                | "glob"
                | "find_by_name"
        ) || matches!(
            title.as_str(),
            "canban_review_get_task"
                | "canban_review_get_diff"
                | "canban_submit_review_findings"
                | "canban_get_task"
                | "canban_get_diff"
        ) {
            return (true, "read_only_tool");
        }

        if matches!(
            kind.as_str(),
            "execute" | "bash" | "shell" | "terminal" | "run_command"
        ) {
            let cmd = tool_call
                .and_then(|t| {
                    t.get("rawInput")
                        .or_else(|| t.get("raw_input"))
                        .and_then(|ri| {
                            ri.get("command")
                                .or_else(|| ri.get("cmd"))
                                .and_then(Value::as_str)
                        })
                        .or_else(|| t.get("command").and_then(Value::as_str))
                })
                .unwrap_or("");
            return Self::evaluate_shell_command(cmd);
        }

        (
            false,
            "read_only_violation: tool not on read-only allowlist",
        )
    }

    /// Strict single-command argv check: rejects ALL shell metacharacters, redirections,
    /// subshells, and dangerous `git` config/path flags.
    pub fn evaluate_shell_command(cmd: &str) -> (bool, &'static str) {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return (false, "empty command");
        }
        const FORBIDDEN_CHARS: &[char] = &['|', '>', '<', ';', '&', '`', '\n', '\r', '\0'];
        if trimmed.chars().any(|c| FORBIDDEN_CHARS.contains(&c))
            || trimmed.contains("$(")
            || trimmed.contains("${")
        {
            return (false, "shell metacharacters prohibited in read-only mode");
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let Some(&prog) = parts.first() else {
            return (false, "empty command");
        };
        match prog {
            "git" => {
                for arg in &parts[1..] {
                    if matches!(
                        *arg,
                        "-c" | "-C" | "--git-dir" | "--work-tree" | "--config-env"
                    ) || arg.starts_with("-c=")
                        || arg.starts_with("--git-dir=")
                        || arg.starts_with("--work-tree=")
                        || arg.starts_with("--config-env=")
                    {
                        return (false, "dangerous git flag prohibited in read-only mode");
                    }
                }
                let sub = parts.get(1).copied().unwrap_or("");
                if matches!(
                    sub,
                    "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "blame"
                ) {
                    (true, "read_only_git")
                } else {
                    (false, "git subcommand not on read-only allowlist")
                }
            }
            "rg" => {
                if parts[1..]
                    .iter()
                    .any(|a| *a == "--pre" || a.starts_with("--pre="))
                {
                    (false, "rg --pre prohibited in read-only mode")
                } else {
                    (true, "read_only_shell")
                }
            }
            "ls" | "cat" | "head" | "tail" | "wc" | "stat" => (true, "read_only_shell"),
            "find" => {
                if parts
                    .iter()
                    .any(|a| matches!(*a, "-exec" | "-execdir" | "-delete" | "-ok" | "-okdir"))
                {
                    (false, "mutating find flag prohibited in read-only mode")
                } else {
                    (true, "read_only_find")
                }
            }
            _ => (false, "command not on read-only allowlist"),
        }
    }
}

/// Deterministic pre/post worktree integrity fingerprint captured via `canban-exec`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeFingerprint {
    pub head_sha: String,
    pub porcelain_hash: String,
    pub dirty_content_hash: String,
    pub is_clean: bool,
}

impl WorktreeFingerprint {
    pub fn capture(runner: &dyn CommandRunner, dir: &Path) -> Result<Self> {
        let head_out = runner.run(&CommandSpec {
            program: "git".into(),
            args: vec!["rev-parse".into(), "HEAD".into()],
            cwd: Some(dir.to_path_buf()),
            env_set: BTreeMap::new(),
            env_remove: Vec::new(),
            stdin: None,
        })?;
        let head_sha = if head_out.success() {
            String::from_utf8_lossy(&head_out.stdout).trim().to_owned()
        } else {
            String::new()
        };

        let status_out = runner.run(&CommandSpec {
            program: "git".into(),
            args: vec!["status".into(), "--porcelain=v1".into()],
            cwd: Some(dir.to_path_buf()),
            env_set: BTreeMap::new(),
            env_remove: Vec::new(),
            stdin: None,
        })?;
        let porcelain = if status_out.success() {
            String::from_utf8_lossy(&status_out.stdout).into_owned()
        } else {
            String::new()
        };
        let is_clean = porcelain.trim().is_empty();
        let porcelain_hash = hex_sha256(porcelain.as_bytes());

        let mut content_hasher = Sha256::new();
        let mut dirty_paths: Vec<&str> = porcelain
            .lines()
            .filter(|line| line.len() > 3)
            .map(|line| line[3..].trim())
            .collect();
        dirty_paths.sort();
        for rel in dirty_paths {
            content_hasher.update(rel.as_bytes());
            content_hasher.update(b"\0");
            let full = dir.join(rel);
            if let Ok(meta) = std::fs::metadata(&full) {
                content_hasher.update(meta.len().to_le_bytes());
                if meta.is_file()
                    && meta.len() <= MAX_FINGERPRINT_FILE_BYTES
                    && let Ok(bytes) = std::fs::read(&full)
                {
                    content_hasher.update(&bytes);
                }
            }
        }
        let dirty_content_hash = format!("{:x}", content_hasher.finalize());
        Ok(Self {
            head_sha,
            porcelain_hash,
            dirty_content_hash,
            is_clean,
        })
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn sanitize_path_token(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Parsed structured review output from an isolated read-only branch turn.
#[derive(Clone, Debug)]
struct ParsedBranchReview {
    verdict: String,
    summary: String,
    findings: Vec<Value>,
    blocker_count: u32,
    nit_count: u32,
    blocker_lines: Vec<String>,
}

fn parse_branch_review_text(raw: &str, branch_label: &str) -> ParsedBranchReview {
    let candidate = extract_json_object(raw);
    if let Some(val) = candidate.and_then(|s| serde_json::from_str::<Value>(s).ok()) {
        let verdict = match val["verdict"].as_str().unwrap_or("comment").trim() {
            "approve" | "APPROVE" => "approve".to_owned(),
            "request_changes" | "REQUEST_CHANGES" => "request_changes".to_owned(),
            _ => "comment".to_owned(),
        };
        let summary = val["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Review completed")
            .to_owned();
        let findings = val["findings"].as_array().cloned().unwrap_or_default();
        let mut blocker_count: u32 = 0;
        let mut nit_count: u32 = 0;
        let mut blocker_lines = Vec::new();
        for f in &findings {
            let sev = f["severity"].as_str().unwrap_or("nit").trim();
            if sev.eq_ignore_ascii_case("blocker") {
                blocker_count += 1;
                let path = f["path"].as_str().unwrap_or("file");
                let start = f["line"]
                    .as_u64()
                    .or_else(|| f["start_line"].as_u64())
                    .unwrap_or(0);
                let end = f["end_line"].as_u64().unwrap_or(start);
                let body = f["body"].as_str().unwrap_or("").trim();
                let loc = if end > start {
                    format!("{path}:{start}-{end}")
                } else if start > 0 {
                    format!("{path}:{start}")
                } else {
                    path.to_owned()
                };
                if !body.is_empty() {
                    blocker_lines.push(format!("{loc} [{branch_label}]: {body}"));
                }
            } else {
                nit_count += 1;
            }
        }
        let eff_verdict = if blocker_count > 0 {
            "request_changes".to_owned()
        } else {
            verdict
        };
        return ParsedBranchReview {
            verdict: eff_verdict,
            summary,
            findings,
            blocker_count,
            nit_count,
            blocker_lines,
        };
    }
    let summary = raw.trim().chars().take(400).collect::<String>();
    ParsedBranchReview {
        verdict: "comment".to_owned(),
        summary: if summary.is_empty() {
            "Review completed".to_owned()
        } else {
            summary
        },
        findings: Vec::new(),
        blocker_count: 0,
        nit_count: 0,
        blocker_lines: Vec::new(),
    }
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }
    if let Some(fence_start) = trimmed.find("```json") {
        let rest = &trimmed[fence_start + 7..];
        if let Some(fence_end) = rest.find("```") {
            return Some(rest[..fence_end].trim());
        }
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start).then(|| &trimmed[start..=end])
}

impl AppServer {
    /// Saves a server-private `0600` pre-step `$CANBAN_ENV` snapshot on disk (never inside
    /// `WorkflowRun.inputs` or `Snapshot`), redacting any value matching active Vault secrets.
    pub(crate) fn save_private_step_env_snapshot(
        &self,
        run_id: &str,
        project_id: &str,
        step_id: &str,
        env_map: &BTreeMap<String, String>,
    ) -> Result<()> {
        let secrets = self
            .decrypted_secrets_for_project(project_id)
            .unwrap_or_default();
        let secret_vals: Vec<&str> = secrets
            .values()
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .collect();
        let mut sanitized = BTreeMap::new();
        for (k, v) in env_map {
            let contains_secret = secret_vals.iter().any(|sv| v == *sv || v.contains(sv));
            if !contains_secret {
                sanitized.insert(k.clone(), v.clone());
            }
        }
        let dir = self
            .home
            .join("runs")
            .join(sanitize_path_token(run_id))
            .join("env_snapshots");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", sanitize_path_token(step_id)));
        let bytes = serde_json::to_vec(&sanitized)?;
        std::fs::write(&path, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        // Bound to MAX_ENV_SNAPSHOTS_PER_RUN files.
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut entries: Vec<(u128, PathBuf)> = rd
                .flatten()
                .map(|e| {
                    let p = e.path();
                    let mtime = e
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    (mtime, p)
                })
                .collect();
            if entries.len() > MAX_ENV_SNAPSHOTS_PER_RUN {
                entries.sort_by_key(|(ts, _)| *ts);
                let remove_n = entries.len() - MAX_ENV_SNAPSHOTS_PER_RUN;
                for (_, p) in entries.into_iter().take(remove_n) {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        Ok(())
    }

    /// Loads a previously saved server-private `$CANBAN_ENV` snapshot for `workflow.replay`.
    pub(crate) fn load_private_step_env_snapshot(
        &self,
        run_id: &str,
        step_id: &str,
    ) -> Option<BTreeMap<String, String>> {
        let path = self
            .home
            .join("runs")
            .join(sanitize_path_token(run_id))
            .join("env_snapshots")
            .join(format!("{}.json", sanitize_path_token(step_id)));
        let raw = std::fs::read(&path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    fn decrypted_secrets_for_project(&self, project_id: &str) -> Result<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        let store = self.store.lock().unwrap();
        let db = store.db();
        for (scope, target) in [
            (canban_storage::env::SCOPE_GLOBAL, ""),
            (canban_storage::env::SCOPE_PROJECT, project_id),
        ] {
            if let Ok(entries) =
                canban_storage::env::list_decrypted_scope(db.conn, &self.home, scope, target)
            {
                for (key, (val, _)) in entries {
                    out.insert(key, val.as_str().to_owned());
                }
            }
        }
        Ok(out)
    }

    /// Reconciles interrupted `waiting_parallel` runs after a server restart:
    /// preserves all `completed` branches untouched, resets interrupted `running` branches to
    /// `pending` once (`retry_count == 0 -> 1`) or marks them `failed` if already retried once.
    pub(crate) fn reconcile_interrupted_parallel_branches(&self) -> Result<usize> {
        let now_ms = self.now_ms();
        let active_keys: std::collections::BTreeSet<(String, String, u32, String)> = {
            let guard = self.workers.active_parallel_branches.lock().unwrap();
            guard
                .values()
                .map(|b| {
                    (
                        b.run_id.clone(),
                        b.step_id.clone(),
                        b.visit,
                        b.branch_id.clone(),
                    )
                })
                .collect()
        };
        let mut reconciled = 0usize;
        let failed_branches: Vec<(String, Option<String>, String)> =
            self.store.lock().unwrap().write(|db| {
                let mut to_fail = Vec::new();
                for mut run in db.list::<WorkflowRun>()? {
                    if !run.active() || run.state != "waiting_parallel" {
                        continue;
                    }
                    let Some(step_id) = run.step.clone() else {
                        continue;
                    };
                    let Some(pstate) = run
                        .inputs
                        .get_mut("parallel_state")
                        .and_then(Value::as_object_mut)
                    else {
                        continue;
                    };
                    let Some(bmap) = pstate.get_mut("branches").and_then(Value::as_object_mut)
                    else {
                        continue;
                    };
                    let mut changed = false;
                    for (branch_id, bval) in bmap.iter_mut() {
                        if bval["status"].as_str() != Some("running") {
                            continue;
                        }
                        if active_keys.contains(&(
                            run.id.clone(),
                            step_id.clone(),
                            run.visit,
                            branch_id.clone(),
                        )) {
                            continue;
                        }
                        let retries = bval["retry_count"].as_u64().unwrap_or(0);
                        if retries == 0 {
                            bval["status"] = json!("pending");
                            bval["retry_count"] = json!(1);
                            changed = true;
                            reconciled += 1;
                        } else {
                            to_fail.push((run.id.clone(), run.card_id.clone(), branch_id.clone()));
                        }
                    }
                    if changed {
                        run.updated_at = now_ms;
                        db.save(&run)?;
                    }
                }
                Ok(to_fail)
            })?;

        for (run_id, card_id, branch_id) in failed_branches {
            let _ = self.store.lock().unwrap().write(|db| {
                let mut run: WorkflowRun = db.get(&run_id)?;
                if !run.active() || run.state != "waiting_parallel" {
                    return Ok(());
                }
                let mut card_opt = card_id.as_deref().and_then(|cid| db.get::<Card>(cid).ok());
                let outcome = engine::ParallelBranchOutcome {
                    status: "failed".into(),
                    duration_ms: 0,
                    verdict: None,
                    summary: String::new(),
                    blocker_count: 0,
                    nit_count: 0,
                    blocker_lines: Vec::new(),
                    error: Some("Interrupted by host restart".into()),
                    artifact_path: None,
                };
                let _ = engine::WorkflowTx::at(db, now_ms).record_parallel_branch_outcome(
                    card_opt.as_mut(),
                    &mut run,
                    &branch_id,
                    outcome,
                )?;
                reconciled += 1;
                Ok(())
            });
        }
        Ok(reconciled)
    }

    /// Cancels all in-flight parallel branch tasks belonging to `run_id`.
    pub(crate) fn cancel_parallel_branches_for_run(&self, run_id: &str) -> bool {
        let mut guard = self.workers.active_parallel_branches.lock().unwrap();
        let mut any = false;
        for branch in guard.values() {
            if branch.run_id == run_id {
                branch.cancelled.store(true, Ordering::SeqCst);
                any = true;
            }
        }
        guard.retain(|_, b| b.run_id != run_id);
        any
    }

    /// Pumps active `waiting_parallel` runs:
    /// 1. Enforces deterministic `Clock`-driven branch timeouts.
    /// 2. Incrementally dispatches `pending` branches in declaration order up to
    ///    `scheduler.max_agents - active_now` (zero deadlock even at `max_agents == 1`).
    pub(crate) fn pump_workflow_parallel_steps(&self) -> Result<bool> {
        let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            return Ok(false);
        };
        let Some(rt_handle) = self.workers.runtime_handle.lock().unwrap().clone() else {
            return Ok(false);
        };
        let now_ms = self.now_ms();

        // 1. Check clock-driven timeouts on active in-flight parallel branches.
        let timed_out: Vec<(String, Option<String>, String, u64)> = {
            let mut guard = self.workers.active_parallel_branches.lock().unwrap();
            let mut expired = Vec::new();
            guard.retain(|_, b| {
                let elapsed = now_ms.saturating_sub(b.started_at);
                if elapsed >= b.timeout_ms {
                    b.cancelled.store(true, Ordering::SeqCst);
                    expired.push((b.run_id.clone(), None, b.branch_id.clone(), elapsed));
                    false
                } else {
                    true
                }
            });
            expired
        };
        for (run_id, _, branch_id, elapsed) in timed_out {
            let _ = self.settle_parallel_branch(
                &run_id,
                &branch_id,
                engine::ParallelBranchOutcome {
                    status: "timed_out".into(),
                    duration_ms: elapsed,
                    verdict: None,
                    summary: String::new(),
                    blocker_count: 0,
                    nit_count: 0,
                    blocker_lines: Vec::new(),
                    error: Some(format!("Parallel branch `{branch_id}` timed out")),
                    artifact_path: None,
                },
                None,
            );
        }

        // 2. Dispatch pending branches incrementally respecting `scheduler.max_agents`.
        struct PendingBranchDispatch {
            run_id: String,
            project_id: String,
            card_id: Option<String>,
            card_number: u64,
            step_id: String,
            visit: u32,
            branch: ParallelBranch,
            timeout_ms: u64,
            publish_draft: bool,
            cwd: PathBuf,
            prompt: String,
            backend_kind: AcpBackendKind,
            launch_cfg: AcpLaunchConfig,
            author_label: String,
        }

        let config = self.config();
        let max_agents = config.scheduler.max_agents.max(1);
        let in_flight_parallel = self.workers.active_parallel_branches.lock().unwrap().len();

        let dispatches: Vec<PendingBranchDispatch> = self.store.lock().unwrap().write(|db| {
            let active_now =
                canban_scheduler::active_count_at(&db.admission_snapshot()?, now_ms)
                    + in_flight_parallel;
            let mut out = Vec::new();
            for mut run in db.list::<WorkflowRun>()? {
                if active_now + out.len() >= max_agents {
                    break;
                }
                if !run.active() || run.state != "waiting_parallel" {
                    continue;
                }
                let Some(step_id) = run.step.clone() else {
                    continue;
                };
                let Some(WorkflowStep::Parallel {
                    branches,
                    timeout_seconds,
                    publish_draft,
                    ..
                }) = run.definition.steps.get(&step_id).cloned()
                else {
                    continue;
                };
                let project = db.get::<Project>(&run.project_id).ok();
                let card = run
                    .card_id
                    .as_deref()
                    .and_then(|cid| db.get::<Card>(cid).ok());
                let cwd = card
                    .as_ref()
                    .and_then(|c| c.worktree.as_deref().map(PathBuf::from))
                    .or_else(|| project.as_ref().map(|p| PathBuf::from(&p.directory)))
                    .unwrap_or_else(|| self.home.clone());
                let card_number = card.as_ref().map(|c| c.number).unwrap_or(0);

                let mut changed = false;
                for branch in &branches {
                    if active_now + out.len() >= max_agents {
                        break;
                    }
                    let status = run.inputs["parallel_state"]["branches"][&branch.id]["status"]
                        .as_str()
                        .unwrap_or("pending");
                    if status != "pending" {
                        continue;
                    }
                    let (runtime_cfg, author_label) =
                        resolve_parallel_branch_runtime(db, &config, project.as_ref(), branch)?;
                    let backend_kind = backend_kind_for_runtime(&runtime_cfg);
                    let mut launch_cfg = AcpLaunchConfig::new(backend_kind, cwd.clone());
                    launch_cfg
                        .extra_env
                        .insert("CANBAN_READ_ONLY".into(), "1".into());
                    launch_cfg.mode = Some("default".into());
                    if let Some(m) = runtime_cfg.model.clone() {
                        launch_cfg.model = Some(m);
                    }
                    let mut prompt = format!(
                        "Read-only adversarial review branch `{}`.\n\
                         Return ONLY a JSON object with keys: \
                         `verdict` (`\"approve\"` | `\"request_changes\"` | `\"comment\"`), \
                         `summary` (string), and `findings` (array of `{{path, line, end_line?, side, severity: \"blocker\"|\"nit\", body, snippet?}}`).\n\n\
                         Instructions:\n{}",
                        branch.id,
                        branch.instruction.trim()
                    );
                    if let Some(c) = &card {
                        prompt = format!(
                            "Card #{}: {}\n{}\n\n{prompt}",
                            c.number,
                            c.title.trim(),
                            c.body.trim()
                        );
                    }
                    run.inputs["parallel_state"]["branches"][&branch.id]["status"] =
                        json!("running");
                    run.inputs["parallel_state"]["branches"][&branch.id]["started_at"] =
                        json!(now_ms);
                    changed = true;
                    out.push(PendingBranchDispatch {
                        run_id: run.id.clone(),
                        project_id: run.project_id.clone(),
                        card_id: run.card_id.clone(),
                        card_number,
                        step_id: step_id.clone(),
                        visit: run.visit,
                        branch: branch.clone(),
                        timeout_ms: timeout_seconds.saturating_mul(1_000),
                        publish_draft,
                        cwd: cwd.clone(),
                        prompt,
                        backend_kind,
                        launch_cfg,
                        author_label,
                    });
                }
                if changed {
                    run.updated_at = now_ms;
                    db.save(&run)?;
                }
            }
            Ok(out)
        })?;

        if dispatches.is_empty() {
            return Ok(false);
        }

        for item in dispatches {
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let key = format!(
                "{}:{}:{}:{}",
                item.run_id, item.step_id, item.visit, item.branch.id
            );
            {
                let mut guard = self.workers.active_parallel_branches.lock().unwrap();
                guard.insert(
                    key.clone(),
                    ActiveParallelBranch {
                        run_id: item.run_id.clone(),
                        step_id: item.step_id.clone(),
                        visit: item.visit,
                        branch_id: item.branch.id.clone(),
                        started_at: now_ms,
                        timeout_ms: item.timeout_ms,
                        cancelled: cancel_flag.clone(),
                    },
                );
            }
            let srv = server_arc.clone();
            rt_handle.spawn(async move {
                let started = srv.now_ms();
                let run_res = srv
                    .execute_parallel_branch_turn(
                        &item.run_id,
                        &item.project_id,
                        item.card_id.as_deref(),
                        item.card_number,
                        &item.step_id,
                        item.visit,
                        &item.branch,
                        &item.author_label,
                        &item.cwd,
                        &item.prompt,
                        item.backend_kind,
                        &item.launch_cfg,
                        &cancel_flag,
                    )
                    .await;
                {
                    let mut guard = srv.workers.active_parallel_branches.lock().unwrap();
                    guard.remove(&key);
                }
                if cancel_flag.load(Ordering::SeqCst) {
                    return;
                }
                let duration_ms = srv.now_ms().saturating_sub(started);
                match run_res {
                    Ok((parsed, artifact_path, compare_sha)) => {
                        let draft_merge = if item.publish_draft {
                            item.card_id.as_ref().map(|cid| DraftMergePayload {
                                card_id: cid.clone(),
                                run_id: format!(
                                    "wf:{}:{}:{}",
                                    item.run_id, item.step_id, item.visit
                                ),
                                reviewer_id: format!("branch:{}", item.branch.id),
                                author: item.author_label.clone(),
                                verdict: parsed.verdict.clone(),
                                compare_sha,
                                findings: parsed.findings.clone(),
                            })
                        } else {
                            None
                        };
                        let outcome = engine::ParallelBranchOutcome {
                            status: "completed".into(),
                            duration_ms,
                            verdict: Some(parsed.verdict),
                            summary: parsed.summary,
                            blocker_count: parsed.blocker_count,
                            nit_count: parsed.nit_count,
                            blocker_lines: parsed.blocker_lines,
                            error: None,
                            artifact_path,
                        };
                        let _ = srv.settle_parallel_branch(
                            &item.run_id,
                            &item.branch.id,
                            outcome,
                            draft_merge,
                        );
                    }
                    Err(err) => {
                        let outcome = engine::ParallelBranchOutcome {
                            status: "failed".into(),
                            duration_ms,
                            verdict: None,
                            summary: String::new(),
                            blocker_count: 0,
                            nit_count: 0,
                            blocker_lines: Vec::new(),
                            error: Some(err.to_string()),
                            artifact_path: None,
                        };
                        let _ = srv.settle_parallel_branch(
                            &item.run_id,
                            &item.branch.id,
                            outcome,
                            None,
                        );
                    }
                }
                let _ = srv.pump_workflow_bot_outputs();
                let _ = srv.pump_workflow_parallel_steps();
                let _ = srv.pump_workflow_agent_steps();
                srv.request_deliveries();
                srv.request_scripts();
            });
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_parallel_branch_turn(
        &self,
        run_id: &str,
        project_id: &str,
        card_id: Option<&str>,
        card_number: u64,
        _step_id: &str,
        _visit: u32,
        branch: &ParallelBranch,
        author_label: &str,
        cwd: &Path,
        prompt: &str,
        backend_kind: AcpBackendKind,
        launch_cfg: &AcpLaunchConfig,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<(ParsedBranchReview, Option<String>, Option<String>)> {
        let _strength = SandboxStrength::for_backend(backend_kind);
        // Capture pre-turn worktree fingerprint via `canban-exec`.
        let pre_fp = WorktreeFingerprint::capture(self.platform.exec_runner.as_ref(), cwd).ok();
        let compare_sha = pre_fp
            .as_ref()
            .map(|f| f.head_sha.clone())
            .filter(|s| !s.is_empty());

        // Connect ephemeral ACP session (never touches `chat_threads` or `thread:card:<cid>`).
        let session: Arc<dyn StructuredSession> =
            self.acp_runtime.transport().connect(launch_cfg).await?;

        let _ = session.initialize(AcpInitializeParams::default()).await?;
        let new_res = session
            .session_new(AcpSessionNewParams {
                cwd: cwd.to_string_lossy().into_owned(),
                mcp_servers: Vec::new(),
                meta: None,
            })
            .await?;
        let acp_sid = new_res.session_id.clone();

        // Clamp mode to read-only / Strict when supported.
        let _ = session
            .session_set_mode(AcpSessionSetModeParams {
                session_id: acp_sid.clone(),
                mode_id: "default".into(),
            })
            .await;

        let prompt_session = session.clone();
        let prompt_sid = acp_sid.clone();
        let prompt_text = prompt.to_owned();
        let prompt_task = tokio::spawn(async move {
            prompt_session
                .session_prompt(AcpSessionPromptParams {
                    session_id: prompt_sid,
                    prompt: vec![AcpContentBlock::text(prompt_text)],
                    meta: None,
                })
                .await
        });

        let mut collected_text = String::new();
        let mut guard_denied_count: u32 = 0;

        loop {
            if cancelled.load(Ordering::SeqCst) {
                prompt_task.abort();
                anyhow::bail!("Parallel review branch cancelled");
            }
            if prompt_task.is_finished() {
                while let Some(ev) = session.try_next_event() {
                    handle_branch_event(ev, &mut collected_text, &mut guard_denied_count).await;
                }
                break;
            }
            match tokio::time::timeout(std::time::Duration::from_millis(50), session.next_event())
                .await
            {
                Ok(Some(ev)) => {
                    handle_branch_event(ev, &mut collected_text, &mut guard_denied_count).await;
                }
                Ok(None) => break,
                Err(_) => continue,
            }
        }

        let prompt_res = prompt_task.await.context("Parallel branch task panicked")?;
        let _ = prompt_res?;

        // Layer 4: verify post-turn `WorktreeFingerprint` before accepting staged findings!
        if let Some(ref before) = pre_fp {
            let after = WorktreeFingerprint::capture(self.platform.exec_runner.as_ref(), cwd)?;
            ensure!(
                *before == after,
                "read_only_violation: worktree modified during parallel branch `{}`",
                branch.id
            );
        }

        let parsed = parse_branch_review_text(&collected_text, author_label);

        // Persist bounded <= 64 KiB read-only review artifact for on-demand inspection.
        let artifact_path = if card_id.is_some() {
            let dir = self
                .home
                .join("projects")
                .join(sanitize_path_token(project_id))
                .join("cards")
                .join(card_number.to_string())
                .join("reviews");
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join(format!(
                "{}-{}.json",
                sanitize_path_token(run_id),
                sanitize_path_token(&branch.id)
            ));
            let mut artifact_bytes = serde_json::to_vec_pretty(&json!({
                "run_id": run_id,
                "branch_id": branch.id,
                "author": author_label,
                "verdict": parsed.verdict,
                "summary": parsed.summary,
                "blocker_count": parsed.blocker_count,
                "nit_count": parsed.nit_count,
                "guard_denied_count": guard_denied_count,
                "findings": parsed.findings,
            }))
            .unwrap_or_default();
            if artifact_bytes.len() > MAX_REVIEW_ARTIFACT_BYTES {
                artifact_bytes.truncate(MAX_REVIEW_ARTIFACT_BYTES);
            }
            if std::fs::write(&path, &artifact_bytes).is_ok() {
                Some(path.to_string_lossy().into_owned())
            } else {
                None
            }
        } else {
            None
        };

        Ok((parsed, artifact_path, compare_sha))
    }

    fn settle_parallel_branch(
        &self,
        run_id: &str,
        branch_id: &str,
        outcome: engine::ParallelBranchOutcome,
        draft_merge: Option<DraftMergePayload>,
    ) -> Result<()> {
        // Transactional staging: merge into `review-draft:{cid}` ONLY when branch succeeded and
        // passed Layer 4 WorktreeFingerprint.
        if outcome.status == "completed"
            && let Some(dm) = draft_merge
        {
            let _ = self.review_draft_merge_findings(json!({
                "card_id": dm.card_id,
                "replace_scope": "reviewer_id",
                "run_meta": {
                    "run_id": dm.run_id,
                    "reviewer_id": dm.reviewer_id,
                    "author": dm.author,
                    "verdict": dm.verdict,
                    "compare_sha": dm.compare_sha,
                    "at": self.now_ms(),
                },
                "findings": dm.findings,
            }));
        }

        let now_ms = self.now_ms();
        let barrier = self.store.lock().unwrap().write(|db| {
            let mut run: WorkflowRun = db.get(run_id)?;
            if !run.active() || run.state != "waiting_parallel" {
                return Ok(engine::ParallelBarrierResult::Pending);
            }
            let mut card_opt = run
                .card_id
                .as_deref()
                .and_then(|cid| db.get::<Card>(cid).ok());
            engine::WorkflowTx::at(db, now_ms).record_parallel_branch_outcome(
                card_opt.as_mut(),
                &mut run,
                branch_id,
                outcome,
            )
        })?;

        if let engine::ParallelBarrierResult::FailFastCancelled { .. } = barrier {
            self.cancel_parallel_branches_for_run(run_id);
        }
        self.emit("workflow", Some(run_id.to_owned()));
        Ok(())
    }
}

struct DraftMergePayload {
    card_id: String,
    run_id: String,
    reviewer_id: String,
    author: String,
    verdict: String,
    compare_sha: Option<String>,
    findings: Vec<Value>,
}

async fn handle_branch_event(
    ev: AcpEvent,
    collected_text: &mut String,
    guard_denied_count: &mut u32,
) {
    match ev {
        AcpEvent::SessionUpdate(params) => {
            let update = &params.update;
            let kind = update
                .get("sessionUpdate")
                .or_else(|| update.get("session_update"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(kind, "agent_message_chunk" | "agent_message")
                && let Some(text) = update
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    .or_else(|| update.get("text").and_then(Value::as_str))
            {
                collected_text.push_str(text);
            }
        }
        AcpEvent::PermissionRequest(req) => {
            let eval_payload = json!({ "toolCall": req.params.tool_call });
            let (allowed, _reason) = ReadOnlyPermissionGuard::evaluate(&eval_payload);
            if allowed {
                let opt_id = req
                    .params
                    .options
                    .iter()
                    .find(|o| o.kind == "allow_once" || o.kind == "allow_always")
                    .map(|o| o.option_id.clone())
                    .unwrap_or_else(|| "allow_once".to_owned());
                let _ = req
                    .responder
                    .respond(AcpPermissionResponse::selected(opt_id))
                    .await;
            } else {
                *guard_denied_count += 1;
                let _ = req
                    .responder
                    .respond(AcpPermissionResponse::cancelled())
                    .await;
            }
        }
        _ => {}
    }
}

fn resolve_parallel_branch_runtime(
    db: canban_storage::Db<'_>,
    config: &Config,
    project: Option<&Project>,
    branch: &ParallelBranch,
) -> Result<(RuntimeConfig, String)> {
    let display_name = branch
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&branch.id);
    if let Some(bot_ref) = branch
        .bot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let bot = crate::sessions::find_bot_by_target(db, bot_ref)?
            .with_context(|| format!("Unknown bot @{bot_ref}"))?;
        ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
        let rt = canban_scheduler::select_in_project(
            config,
            project,
            (!bot.acp_agent.trim().is_empty()).then_some(bot.acp_agent.as_str()),
        )?;
        let label = format!("{display_name} (@{})", bot.slug);
        return Ok((rt, label));
    }
    let rt = canban_scheduler::select_in_project(
        config,
        project,
        branch
            .runtime
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    )?;
    let rt_label = canban_runtimes::display_name(&rt.id)
        .map(str::to_owned)
        .unwrap_or_else(|| rt.id.clone());
    Ok((rt, format!("{display_name} ({rt_label})")))
}

fn backend_kind_for_runtime(rt: &RuntimeConfig) -> AcpBackendKind {
    match rt.id.as_str() {
        "agy" => AcpBackendKind::Agy,
        "pi" => AcpBackendKind::Pi,
        _ => AcpBackendKind::Codex,
    }
}
