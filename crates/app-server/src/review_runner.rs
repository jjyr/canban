//! Shared, isolated, defense-in-depth read-only ACP review runner for:
//! - Card #214 (`ReviewTrigger::OnDemand` — human-triggered **Ask Reviewer**), and
//! - Card #213 (`ReviewTrigger::WorkflowParallel` — automated Workflow `parallel` review branches).
//!
//! # Isolation & Security Invariants
//!
//! 1. **Ephemeral session isolation**: Every run allocates `thread:review:<card_id>:<run_id>` and
//!    never writes to `thread:card:<card_id>`, never inserts into `chat_threads`, and never
//!    touches or evicts the primary Task Agent's warm `LiveAcpSession`.
//! 2. **Four-layer read-only enforcement**:
//!    - Layer 1: Backend sandbox/mode (`OsEnforced` for Codex `sandbox: "read-only"` +
//!      `sandboxPolicy: { type: "readOnly" }` + `approvalPolicy: "on-request"`;
//!      `ProtocolGuarded` for Agy/Pi forced to `AcpExecutionMode::Strict`).
//!    - Layer 2: Pump-level [`ReadOnlyPermissionGuard`] (deny-by-default; single-command
//!      argv-only shell validation rejecting all shell metacharacters/redirections/subshells and
//!      dangerous `git` flags; circuit breaker after 3 denied write attempts).
//!    - Layer 3: Scoped ephemeral MCP token (`McpActorKind::ReviewRunner`,
//!      `enabled_toolsets = ["review_readonly"]`) revoked via RAII guard on exit.
//!    - Layer 4: Pre/post [`WorktreeFingerprint`] integrity guard. `ProtocolGuarded` backends are
//!      blocked from launching while the primary Task Agent has an active turn on the card.
//! 3. **Transactional in-memory staging**: `canban_submit_review_findings` stages validated
//!    findings in memory on the active run (last valid call wins) and commits to `editor_drafts`
//!    via `review.draft.merge_findings` ONLY after turn completion and Layer 4 pass.
//! 4. **Trigger-scoped concurrency**: `OnDemand` uses a bounded interactive pool
//!    (`MAX_INTERACTIVE_REVIEWS = 2` host-wide, max `1` per `card_id`); `WorkflowParallel`
//!    respects caller/scheduler concurrency (`scheduler.max_agents`).

use crate::AppServer;
use crate::acp_runtime::{TurnCancelToken, map_profile_backend};
use anyhow::{Context, Result, bail, ensure};
use canban_acp::{
    AcpBackendKind, AcpContentBlock, AcpEvent, AcpExecutionMode, AcpInitializeParams,
    AcpPermissionOption, AcpPermissionOutcome, AcpPermissionResponse, AcpSessionCancelParams,
    AcpSessionPromptParams, AcpSessionSetModeParams, AcpSessionSetModelParams, McpBridgeConfig,
    is_acp_cancel_error, is_acp_method_not_found, resolve_backend_mode, resolve_backend_model_id,
};
use canban_bots::{ResourceRef, SourceTrust};
use canban_exec::CommandSpec;
use canban_mcp::{McpActorKind, McpTokenClaims};
use canban_types::{ActiveReviewRun, Card, Project, ReviewDraft, ReviewRunMeta, ReviewSeverity};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const DEFAULT_REVIEW_TIMEOUT_MS: u64 = 180_000;
pub const MAX_REVIEW_TIMEOUT_MS: u64 = 600_000;
pub const MAX_INTERACTIVE_REVIEWS: usize = 2;
pub const MAX_REVIEW_FINDINGS_PER_RUN: usize = 50;
pub const MAX_REVIEW_ARTIFACT_BYTES: usize = 64 * 1024;
const MAX_DENIED_WRITE_ATTEMPTS: u32 = 3;
const CANCEL_SETTLE_TIMEOUT_MS: u64 = 5_000;

/// Target reviewer identity selected by the user (#214) or Workflow branch (#213).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewTarget {
    /// Borrow persona + runtime/model from an enabled Bot, overriding cwd/mode/MCP to read-only.
    Bot { bot_id: String },
    /// Explicit heterogeneous runtime + optional model/reasoning effort override.
    Runtime {
        runtime_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
    },
}

/// Origin trigger controlling concurrency policy and draft/artifact persistence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewTrigger {
    /// Card #214: human-initiated on-demand review from Diff toolbar / Mobile.
    OnDemand { request_key: String },
    /// Card #213: automated workflow parallel branch review.
    WorkflowParallel {
        workflow_run_id: String,
        step_key: String,
        branch_id: String,
        visit: u32,
    },
}

impl ReviewTrigger {
    pub fn as_wire_str(&self) -> &'static str {
        match self {
            Self::OnDemand { .. } => "on_demand",
            Self::WorkflowParallel { .. } => "workflow_parallel",
        }
    }

    pub fn is_on_demand(&self) -> bool {
        matches!(self, Self::OnDemand { .. })
    }
}

/// Honest classification of read-only enforcement strength per ACP backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStrength {
    /// OS-level read-only filesystem sandbox (`codex app-server` `sandboxPolicy: readOnly`).
    OsEnforced,
    /// Protocol-level `Strict` mode + argv-only permission guard + pre/post `WorktreeFingerprint`.
    ProtocolGuarded,
}

impl SandboxStrength {
    pub const fn for_backend(backend: AcpBackendKind) -> Self {
        match backend {
            AcpBackendKind::Codex => Self::OsEnforced,
            AcpBackendKind::Agy | AcpBackendKind::Pi => Self::ProtocolGuarded,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OsEnforced => "os_enforced",
            Self::ProtocolGuarded => "protocol_guarded",
        }
    }
}

/// Single line-anchored finding emitted by a read-only reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFindingInput {
    pub path: String,
    #[serde(alias = "line")]
    pub start_line: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u64>,
    #[serde(default = "default_side")]
    pub side: String,
    pub severity: ReviewSeverity,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunk_header: Option<String>,
}

fn default_side() -> String {
    "RIGHT".to_owned()
}

/// Canonical structured output submitted via `canban_submit_review_findings` or fenced JSON fallback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFindingsPayload {
    #[serde(default = "default_verdict")]
    pub verdict: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<ReviewFindingInput>,
}

fn default_verdict() -> String {
    "comment".to_owned()
}

/// Request specification for [`AppServer::start_readonly_review`] / [`AppServer::execute_readonly_review`].
#[derive(Clone, Debug)]
pub struct ReadOnlyReviewRequest {
    pub card_id: String,
    pub target: ReviewTarget,
    pub trigger: ReviewTrigger,
    pub focus: Option<String>,
    pub timeout_ms: u64,
    /// When `true`, commits staged findings into canonical `review-draft:{cid}` after Layer 4 passes.
    pub merge_into_draft: bool,
    /// `"run_id"` (idempotent per-run) or `"reviewer_id"` (replaces prior pass by same reviewer).
    pub replace_scope: String,
    /// When `true`, writes a bounded `<= 64 KiB` read-only summary artifact under the card directory.
    pub persist_artifact: bool,
}

impl ReadOnlyReviewRequest {
    pub fn on_demand(card_id: String, target: ReviewTarget, request_key: String) -> Self {
        Self {
            card_id,
            target,
            trigger: ReviewTrigger::OnDemand { request_key },
            focus: None,
            timeout_ms: DEFAULT_REVIEW_TIMEOUT_MS,
            merge_into_draft: true,
            replace_scope: "reviewer_id".to_owned(),
            persist_artifact: false,
        }
    }
}

/// Successful outcome of a completed read-only review run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadOnlyReviewOutcome {
    pub run_id: String,
    pub card_id: String,
    pub reviewer_id: String,
    pub author: String,
    pub enforcement: SandboxStrength,
    pub compare_sha: Option<String>,
    pub verdict: String,
    pub summary: String,
    pub findings: Vec<ReviewFindingInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_draft: Option<ReviewDraft>,
}

/// Deterministic pre/post worktree integrity fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeFingerprint {
    pub head_sha: String,
    pub status_porcelain_hash: String,
    pub diff_stat_hash: String,
}

impl WorktreeFingerprint {
    pub fn capture(exec: &dyn canban_exec::CommandRunner, cwd: &Path) -> Result<Self> {
        let head = run_git_capture(exec, cwd, &["rev-parse", "HEAD"])
            .unwrap_or_default()
            .trim()
            .to_owned();
        let status =
            run_git_capture(exec, cwd, &["status", "--porcelain=v1", "-uall"]).unwrap_or_default();
        let diff = run_git_capture(exec, cwd, &["diff", "--no-ext-diff"]).unwrap_or_default();
        Ok(Self {
            head_sha: head,
            status_porcelain_hash: sha256_hex(status.as_bytes()),
            diff_stat_hash: sha256_hex(diff.as_bytes()),
        })
    }
}

fn run_git_capture(
    exec: &dyn canban_exec::CommandRunner,
    cwd: &Path,
    args: &[&str],
) -> Result<String> {
    let spec = CommandSpec::new("git")
        .args(args.iter().copied())
        .cwd(cwd.to_path_buf());
    let out = exec.run(&spec)?;
    if out.status_code != 0 {
        bail!("git {} exited with {}", args.join(" "), out.status_code);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Decision returned by [`ReadOnlyPermissionGuard::evaluate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionGuardDecision {
    Allow,
    Deny { reason: String },
}

/// Layer 2 deny-by-default permission guard for read-only review turns.
///
/// Rejects ALL shell metacharacters, redirections, subshells, dangerous `git` config/repo flags,
/// and any unrecognized or mutating tool calls.
pub struct ReadOnlyPermissionGuard;

const ALLOWLISTED_READONLY_TOOLS: &[&str] = &[
    "read_file",
    "view_file",
    "view_file_outline",
    "view_code_item",
    "list_dir",
    "find_by_name",
    "grep_search",
    "search_files",
    "glob",
    "read",
    "canban_review_get_task",
    "canban_review_get_diff",
    "canban_submit_review_findings",
    "canban_get_task",
    "canban_get_diff",
];

const SHELL_TOOL_NAMES: &[&str] = &[
    "run_command",
    "bash",
    "sh",
    "shell",
    "exec",
    "terminal",
    "execute_command",
    "command",
];

const ALLOWLISTED_GIT_SUBCOMMANDS: &[&str] = &["diff", "status", "log", "show", "rev-parse"];

const BLOCKED_GIT_FLAGS: &[&str] = &[
    "-c",
    "-C",
    "--git-dir",
    "--work-tree",
    "--exec-path",
    "--upload-pack",
    "--config-env",
    "--output",
    "-o",
    "--ext-diff",
];

const ALLOWLISTED_SIMPLE_READ_CMDS: &[&str] = &["rg", "fd", "ls", "cat", "head", "tail", "wc"];

impl ReadOnlyPermissionGuard {
    pub fn evaluate(tool_call: &Value) -> PermissionGuardDecision {
        let name = tool_call
            .get("name")
            .or_else(|| tool_call.get("toolName"))
            .or_else(|| tool_call.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let kind = tool_call
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let lower_name = name.to_ascii_lowercase();

        // Explicit write/mutation kinds are always denied immediately.
        if matches!(
            kind.as_str(),
            "edit" | "write" | "delete" | "patch" | "modify" | "move"
        ) {
            return PermissionGuardDecision::Deny {
                reason: format!("mutating tool kind '{kind}' denied in read-only review"),
            };
        }

        // Pure allowlisted read-only tools (by normalized name or suffix after MCP prefix).
        let short_name = lower_name
            .rsplit('/')
            .next()
            .unwrap_or(&lower_name)
            .rsplit(':')
            .next()
            .unwrap_or(&lower_name);
        if ALLOWLISTED_READONLY_TOOLS
            .iter()
            .any(|allowed| *allowed == short_name || *allowed == lower_name)
        {
            return PermissionGuardDecision::Allow;
        }

        // Shell/command execution requests require strict single-command argv-only verification.
        let is_shell = kind == "execute"
            || SHELL_TOOL_NAMES
                .iter()
                .any(|s| *s == short_name || lower_name.contains(s));
        if is_shell {
            let raw_cmd = extract_command_string(tool_call);
            return match raw_cmd {
                Some(cmd) => Self::evaluate_shell_command(&cmd),
                None => PermissionGuardDecision::Deny {
                    reason: "shell tool request missing inspectable command string".to_owned(),
                },
            };
        }

        PermissionGuardDecision::Deny {
            reason: format!(
                "unrecognized or write-capable tool '{name}' denied in read-only review"
            ),
        }
    }

    pub fn evaluate_shell_command(raw: &str) -> PermissionGuardDecision {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return PermissionGuardDecision::Deny {
                reason: "empty shell command denied".to_owned(),
            };
        }
        // Reject ALL shell metacharacters, redirections, subshells, and control operators.
        const FORBIDDEN_CHARS: &[char] =
            &['|', '>', '<', ';', '&', '`', '\n', '\r', '\0', '(', ')'];
        if trimmed.chars().any(|c| FORBIDDEN_CHARS.contains(&c)) || trimmed.contains("$(") {
            return PermissionGuardDecision::Deny {
                reason: "shell metacharacters or redirections denied in read-only review"
                    .to_owned(),
            };
        }

        let tokens = match split_simple_argv(trimmed) {
            Some(t) if !t.is_empty() => t,
            _ => {
                return PermissionGuardDecision::Deny {
                    reason: "unparseable shell argv denied in read-only review".to_owned(),
                };
            }
        };

        let prog = tokens[0].as_str();
        if prog == "git" {
            let mut subcmd: Option<&str> = None;
            for arg in &tokens[1..] {
                if BLOCKED_GIT_FLAGS
                    .iter()
                    .any(|bad| arg == bad || arg.starts_with(&format!("{bad}=")))
                {
                    return PermissionGuardDecision::Deny {
                        reason: format!("blocked git flag '{arg}' in read-only review"),
                    };
                }
                if subcmd.is_none() && !arg.starts_with('-') {
                    subcmd = Some(arg.as_str());
                }
            }
            return match subcmd {
                Some(sc) if ALLOWLISTED_GIT_SUBCOMMANDS.contains(&sc) => {
                    PermissionGuardDecision::Allow
                }
                Some(sc) => PermissionGuardDecision::Deny {
                    reason: format!("mutating or non-allowlisted git subcommand '{sc}' denied"),
                },
                None => PermissionGuardDecision::Deny {
                    reason: "git invocation missing subcommand".to_owned(),
                },
            };
        }

        if ALLOWLISTED_SIMPLE_READ_CMDS.contains(&prog) {
            if prog == "fd" {
                const BLOCKED_FD_FLAGS: &[&str] = &["-x", "--exec", "-X", "--exec-batch"];
                for arg in &tokens[1..] {
                    if BLOCKED_FD_FLAGS
                        .iter()
                        .any(|bad| arg == bad || arg.starts_with(&format!("{bad}=")))
                    {
                        return PermissionGuardDecision::Deny {
                            reason: format!("blocked fd exec flag '{arg}' in read-only review"),
                        };
                    }
                }
            } else if prog == "rg" {
                for arg in &tokens[1..] {
                    if arg == "--pre" || arg.starts_with("--pre=") {
                        return PermissionGuardDecision::Deny {
                            reason: format!(
                                "blocked rg preprocessor flag '{arg}' in read-only review"
                            ),
                        };
                    }
                }
            }
            return PermissionGuardDecision::Allow;
        }

        PermissionGuardDecision::Deny {
            reason: format!("non-allowlisted command '{prog}' denied in read-only review"),
        }
    }
}

fn extract_command_string(tool_call: &Value) -> Option<String> {
    let raw_input = tool_call
        .get("rawInput")
        .or_else(|| tool_call.get("raw_input"))
        .or_else(|| tool_call.get("input"))
        .or_else(|| tool_call.get("arguments"));
    if let Some(inp) = raw_input {
        for key in ["command", "CommandLine", "cmd", "script"] {
            if let Some(s) = inp.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(s.to_owned());
            }
        }
        if let Some(arr) = inp.get("argv").and_then(Value::as_array) {
            let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if !parts.is_empty() {
                return Some(parts.join(" "));
            }
        }
    }
    tool_call
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn split_simple_argv(raw: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Some(out)
}

fn select_permission_option(options: &[AcpPermissionOption], allow: bool) -> AcpPermissionResponse {
    if allow {
        if let Some(opt) = options
            .iter()
            .find(|o| o.kind.to_ascii_lowercase().contains("allow"))
            .or_else(|| options.first())
        {
            return AcpPermissionResponse::selected(opt.option_id.clone());
        }
    } else if let Some(opt) = options.iter().find(|o| {
        let k = o.kind.to_ascii_lowercase();
        k.contains("reject") || k.contains("deny") || k.contains("cancel")
    }) {
        return AcpPermissionResponse::selected(opt.option_id.clone());
    }
    AcpPermissionResponse {
        outcome: AcpPermissionOutcome::Cancelled,
    }
}

struct ActiveReviewSlot {
    status: ActiveReviewRun,
    cancel: TurnCancelToken,
    staged: Option<ReviewFindingsPayload>,
}

/// Per-`AppServer` leaf owner for active read-only review runs and in-memory staged findings.
#[derive(Default)]
pub(crate) struct ReviewRunnerState {
    slots: Mutex<BTreeMap<String, ActiveReviewSlot>>,
}

impl ReviewRunnerState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn active_runs(&self) -> Vec<ActiveReviewRun> {
        self.slots
            .lock()
            .unwrap()
            .values()
            .map(|s| s.status.clone())
            .collect()
    }

    fn insert_slot(
        &self,
        status: ActiveReviewRun,
        cancel: TurnCancelToken,
        is_on_demand: bool,
    ) -> Result<()> {
        let mut guard = self.slots.lock().unwrap();
        if is_on_demand {
            if guard
                .values()
                .any(|s| s.status.trigger == "on_demand" && s.status.card_id == status.card_id)
            {
                bail!(
                    "review_already_running: an Ask Reviewer run is already active for this task"
                );
            }
            let interactive_count = guard
                .values()
                .filter(|s| s.status.trigger == "on_demand")
                .count();
            if interactive_count >= MAX_INTERACTIVE_REVIEWS {
                bail!(
                    "review_concurrency_limit: at most {MAX_INTERACTIVE_REVIEWS} interactive reviews may run concurrently"
                );
            }
        }
        guard.insert(
            status.run_id.clone(),
            ActiveReviewSlot {
                status,
                cancel,
                staged: None,
            },
        );
        Ok(())
    }

    fn update_phase(&self, run_id: &str, phase: &str, progress_text: Option<String>) {
        if let Some(slot) = self.slots.lock().unwrap().get_mut(run_id) {
            slot.status.phase = phase.to_owned();
            if let Some(txt) = progress_text {
                let capped: String = txt.chars().take(120).collect();
                slot.status.progress_text = Some(capped);
            }
        }
    }

    pub(crate) fn stage_findings(
        &self,
        run_id: &str,
        card_id: &str,
        payload: ReviewFindingsPayload,
    ) -> Result<usize> {
        let mut guard = self.slots.lock().unwrap();
        let slot = guard
            .get_mut(run_id)
            .context("Unknown or already-finished review run")?;
        ensure!(
            slot.status.card_id == card_id,
            "Review run '{}' is not scoped to card '{}'",
            run_id,
            card_id
        );
        let count = payload.findings.len();
        slot.staged = Some(payload);
        slot.status.phase = "emitting".to_owned();
        Ok(count)
    }

    fn take_staged(&self, run_id: &str) -> Option<ReviewFindingsPayload> {
        self.slots
            .lock()
            .unwrap()
            .get_mut(run_id)
            .and_then(|s| s.staged.take())
    }

    fn cancel_for_card(&self, card_id: &str, run_id: Option<&str>) -> Option<String> {
        let mut guard = self.slots.lock().unwrap();
        let target_id = if let Some(rid) = run_id.map(str::trim).filter(|s| !s.is_empty()) {
            guard
                .get(rid)
                .filter(|s| s.status.card_id == card_id)
                .map(|_| rid.to_owned())
        } else {
            guard
                .values()
                .find(|s| s.status.card_id == card_id && s.status.trigger == "on_demand")
                .map(|s| s.status.run_id.clone())
        }?;
        if let Some(slot) = guard.get_mut(&target_id) {
            slot.status.phase = "cancelling".to_owned();
            slot.cancel.cancel();
        }
        Some(target_id)
    }

    fn remove_slot(&self, run_id: &str) -> Option<ActiveReviewSlot> {
        self.slots.lock().unwrap().remove(run_id)
    }

    #[allow(dead_code)]
    pub fn cancel_all(&self) {
        for slot in self.slots.lock().unwrap().values_mut() {
            slot.status.phase = "cancelling".to_owned();
            slot.cancel.cancel();
        }
    }
}

struct ResolvedReviewTarget {
    reviewer_id: String,
    author: String,
    backend_kind: AcpBackendKind,
    enforcement: SandboxStrength,
    profile_id: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    bot_system_prompt: Option<String>,
}

struct PreparedReviewRun {
    run_id: String,
    card: Card,
    project: Project,
    cwd: String,
    base_ref: String,
    compare_ref: String,
    compare_sha: Option<String>,
    target: ResolvedReviewTarget,
    active_run: ActiveReviewRun,
    cancel: TurnCancelToken,
    concurrent_task_active: bool,
    pre_fingerprint: WorktreeFingerprint,
    req: ReadOnlyReviewRequest,
}

impl AppServer {
    pub(crate) fn active_review_runs(&self) -> Vec<ActiveReviewRun> {
        self.review_runner.active_runs()
    }

    pub(crate) fn stage_review_findings(
        &self,
        run_id: &str,
        card_id: &str,
        raw: &Value,
    ) -> Result<Value> {
        let payload = parse_and_validate_findings_payload(raw)?;
        let count = self
            .review_runner
            .stage_findings(run_id, card_id, payload)?;
        self.emit("runtime", Some(card_id.to_owned()));
        Ok(json!({
            "staged": true,
            "run_id": run_id,
            "card_id": card_id,
            "finding_count": count,
        }))
    }

    pub(crate) fn cancel_readonly_review(
        &self,
        card_id: &str,
        run_id: Option<&str>,
    ) -> Result<Value> {
        let cancelled_id = self.review_runner.cancel_for_card(card_id, run_id);
        if cancelled_id.is_some() {
            self.emit("runtime", Some(card_id.to_owned()));
        }
        Ok(json!({
            "cancelled": cancelled_id.is_some(),
            "card_id": card_id,
            "run_id": cancelled_id,
        }))
    }

    /// Non-blocking start for Card #214 (`review.ask`): validates, reserves slot, prepares
    /// worktree, captures pre-run fingerprint, spawns isolated async task, and returns receipt.
    pub(crate) fn start_readonly_review(
        &self,
        req: ReadOnlyReviewRequest,
    ) -> Result<ActiveReviewRun> {
        let prepared = self.prepare_readonly_review(req)?;
        let receipt = prepared.active_run.clone();
        self.emit("runtime", Some(receipt.card_id.clone()));

        let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            self.review_runner.remove_slot(&receipt.run_id);
            bail!("AppServer shutting down");
        };

        let run_future = async move {
            let _ = server_arc.drive_prepared_review(prepared).await;
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(run_future);
        } else if !self.spawn_bg(run_future) {
            // Fallback for synchronous callers without an attached tokio runtime (e.g. retained tests).
            if let Some(server_arc2) = self.self_weak.get().and_then(std::sync::Weak::upgrade) {
                let rid = receipt.run_id.clone();
                let _ = server_arc2.cancel_readonly_review(&receipt.card_id, Some(&rid));
            }
        }

        Ok(receipt)
    }

    /// Awaitable execution entry point for Card #213 (`WorkflowParallel` branches) and DST.
    pub async fn execute_readonly_review(
        &self,
        req: ReadOnlyReviewRequest,
    ) -> Result<ReadOnlyReviewOutcome> {
        let prepared = self.prepare_readonly_review(req)?;
        self.emit("runtime", Some(prepared.card.id.clone()));
        self.drive_prepared_review(prepared).await
    }

    fn prepare_readonly_review(&self, mut req: ReadOnlyReviewRequest) -> Result<PreparedReviewRun> {
        req.timeout_ms = req.timeout_ms.clamp(1_000, MAX_REVIEW_TIMEOUT_MS);
        let config = self.config();
        let (card, bound_project, resolved_target) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let c: Card = db.get(&req.card_id)?;
            ensure!(c.active(), "Restore the Task before asking a reviewer");
            ensure!(!c.resolved(), "Resolved Tasks do not need a new review");
            let proj: Project = db.get(&c.project_id)?;
            let bound = self.bound_project(&proj, &c);
            let target = self.resolve_review_target(db, &config, Some(&bound), &req.target)?;
            (c, bound, target)
        };

        let card_thread_id = format!("thread:card:{}", card.id);
        let concurrent_task_active = self.acp_runtime.has_active_turn(&card_thread_id);
        if concurrent_task_active && resolved_target.enforcement == SandboxStrength::ProtocolGuarded
        {
            bail!(
                "review_blocked_task_active: '{}' is protocol-guarded and cannot run while the Task Agent is actively editing this worktree; choose Codex or wait for the turn to finish",
                resolved_target.author
            );
        }

        let has_ready_worktree = card.worktree.as_deref().is_some_and(|wt| {
            !wt.is_empty()
                && card.branch.as_deref().is_some_and(|b| !b.is_empty())
                && card
                    .workspace
                    .as_ref()
                    .is_some_and(|w| w.directory == bound_project.directory && w.path == wt)
                && self.ops().host.is_dir(Path::new(wt))
        });
        let (prepared_card, prepared_project) = if has_ready_worktree {
            (card, bound_project)
        } else {
            let _gate = self.gates.terminal.lock().unwrap();
            self.ensure_card_worktree(&card.id, None)?
        };
        let cwd = prepared_card
            .worktree
            .clone()
            .unwrap_or_else(|| prepared_project.directory.clone());

        let base_ref = prepared_card
            .workspace
            .as_ref()
            .and_then(|w| w.target_branch.clone())
            .or_else(|| prepared_project.target_branch.clone())
            .unwrap_or_else(|| "main".into());
        let compare_ref = prepared_card
            .branch
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "HEAD".into());

        let pre_fingerprint =
            WorktreeFingerprint::capture(self.platform.exec_runner.as_ref(), Path::new(&cwd))?;
        let compare_sha = if !pre_fingerprint.head_sha.is_empty() {
            Some(pre_fingerprint.head_sha.clone())
        } else {
            self.ops().head_sha(Path::new(&cwd))
        };

        let run_id = match &req.trigger {
            ReviewTrigger::OnDemand { .. } => format!("rev-{}", self.next_id()),
            ReviewTrigger::WorkflowParallel {
                workflow_run_id,
                step_key,
                visit,
                ..
            } => format!("wf:{workflow_run_id}:{step_key}:{visit}:{}", self.next_id()),
        };

        let started_at = self.now_ms();
        let active_run = ActiveReviewRun {
            run_id: run_id.clone(),
            card_id: prepared_card.id.clone(),
            reviewer_id: resolved_target.reviewer_id.clone(),
            author: resolved_target.author.clone(),
            enforcement: resolved_target.enforcement.as_str().to_owned(),
            phase: "starting".to_owned(),
            progress_text: Some("Inspecting diff".to_owned()),
            started_at,
            trigger: req.trigger.as_wire_str().to_owned(),
        };
        let cancel = TurnCancelToken::new();
        self.review_runner.insert_slot(
            active_run.clone(),
            cancel.clone(),
            req.trigger.is_on_demand(),
        )?;

        Ok(PreparedReviewRun {
            run_id,
            card: prepared_card,
            project: prepared_project,
            cwd,
            base_ref,
            compare_ref,
            compare_sha,
            target: resolved_target,
            active_run,
            cancel,
            concurrent_task_active,
            pre_fingerprint,
            req,
        })
    }

    fn resolve_review_target(
        &self,
        db: canban_storage::Db<'_>,
        config: &canban_types::Config,
        project: Option<&Project>,
        target: &ReviewTarget,
    ) -> Result<ResolvedReviewTarget> {
        let default_acp_agent =
            crate::bots::resolve_default_acp_agent(config, self.platform.exec_runner.as_ref());
        match target {
            ReviewTarget::Bot { bot_id } => {
                let raw = bot_id.trim().trim_start_matches('@');
                ensure!(!raw.is_empty(), "Reviewer bot_id must not be empty");
                let bot = db
                    .list_bots()?
                    .into_iter()
                    .find(|b| b.id == raw || b.slug == raw)
                    .with_context(|| format!("Reviewer Bot '{raw}' not found"))?;
                ensure!(
                    bot.enabled,
                    "Reviewer Bot '{}' is disabled; enable it before requesting a review",
                    bot.name
                );
                let rt_hint = if !bot.acp_agent.trim().is_empty() {
                    Some(bot.acp_agent.as_str())
                } else if !bot.profile_id.trim().is_empty() {
                    Some(bot.profile_id.as_str())
                } else {
                    None
                };
                let profile = crate::review::resolve_review_profile(
                    config,
                    project,
                    rt_hint,
                    &default_acp_agent,
                    &self.home,
                )?;
                let backend_kind = map_profile_backend(
                    canban_runtimes::AcpBackendKind::parse(&profile.id)
                        .unwrap_or(canban_runtimes::AcpBackendKind::Agy),
                );
                let author = if bot.name.trim().is_empty() {
                    bot.slug.clone()
                } else {
                    bot.name.clone()
                };
                let reviewer_id = format!("bot:{}", bot.slug);
                Ok(ResolvedReviewTarget {
                    reviewer_id,
                    author,
                    backend_kind,
                    enforcement: SandboxStrength::for_backend(backend_kind),
                    profile_id: profile.id,
                    model: bot.model.clone().filter(|s| !s.trim().is_empty()),
                    reasoning_effort: bot
                        .reasoning_effort
                        .clone()
                        .filter(|s| !s.trim().is_empty()),
                    bot_system_prompt: (!bot.role_instruction.trim().is_empty())
                        .then_some(bot.role_instruction),
                })
            }
            ReviewTarget::Runtime {
                runtime_id,
                model,
                reasoning_effort,
            } => {
                let explicit = runtime_id.trim().trim_start_matches('@');
                let profile = crate::review::resolve_review_profile(
                    config,
                    project,
                    (!explicit.is_empty()).then_some(explicit),
                    &default_acp_agent,
                    &self.home,
                )?;
                let backend_kind = map_profile_backend(
                    canban_runtimes::AcpBackendKind::parse(&profile.id)
                        .unwrap_or(canban_runtimes::AcpBackendKind::Agy),
                );
                let model_clean = model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let effort_clean = reasoning_effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let display_rt = canban_runtimes::display_name(&profile.id)
                    .unwrap_or(&profile.id)
                    .to_owned();
                let reviewer_id = match &model_clean {
                    Some(m) => format!("runtime:{}:{m}", profile.id),
                    None => format!("runtime:{}", profile.id),
                };
                Ok(ResolvedReviewTarget {
                    reviewer_id,
                    author: display_rt,
                    backend_kind,
                    enforcement: SandboxStrength::for_backend(backend_kind),
                    profile_id: profile.id,
                    model: model_clean,
                    reasoning_effort: effort_clean,
                    bot_system_prompt: None,
                })
            }
        }
    }

    async fn drive_prepared_review(
        &self,
        prepared: PreparedReviewRun,
    ) -> Result<ReadOnlyReviewOutcome> {
        let run_id = prepared.run_id.clone();
        let card_id = prepared.card.id.clone();
        let proc_token_id = format!("review-proc-{run_id}");

        struct ReviewCleanupGuard<'a> {
            server: &'a AppServer,
            run_id: String,
            card_id: String,
            proc_token_id: String,
        }
        impl Drop for ReviewCleanupGuard<'_> {
            fn drop(&mut self) {
                self.server.mcp_registry.revoke_session(&self.proc_token_id);
                self.server.review_runner.remove_slot(&self.run_id);
                self.server.emit("runtime", Some(self.card_id.clone()));
            }
        }
        let _cleanup = ReviewCleanupGuard {
            server: self,
            run_id: run_id.clone(),
            card_id: card_id.clone(),
            proc_token_id: proc_token_id.clone(),
        };

        let now_ms = self.now_ms();
        let deadline_ms = now_ms.saturating_add(prepared.req.timeout_ms);
        let claims = McpTokenClaims {
            actor_kind: McpActorKind::ReviewRunner,
            bot_id: None,
            scope_id: Some(run_id.clone()),
            resource_ref: Some(ResourceRef {
                kind: "card".to_owned(),
                id: card_id.clone(),
                scope_id: Some(prepared.project.id.clone()),
            }),
            source_trust: SourceTrust::TrustedOwner,
            enabled_toolsets: vec!["review_readonly".to_owned()],
            issued_at: now_ms as i64,
            expires_at: (deadline_ms as i64).saturating_add(30_000),
        };
        let raw_token = self.mcp_registry.issue_token(&proc_token_id, claims)?;
        let mcp_bridge = McpBridgeConfig::new(
            self.cli.to_string_lossy().into_owned(),
            raw_token,
            self.mcp_endpoint().to_string_lossy().into_owned(),
        );

        let system_prompt = build_readonly_review_system_prompt(&prepared);
        let user_prompt = build_readonly_review_user_prompt(&prepared);

        let config = self.config();
        let profile = self.resolve_acp_runtime(&config, &prepared.target.profile_id)?;
        let (_, mut launch_cfg) = self.build_acp_launch_config(
            &profile,
            &prepared.cwd,
            mcp_bridge,
            Some(system_prompt.clone()),
        )?;
        // Layer 1: Always force Strict mode regardless of Bot/Runtime defaults; strip pre_args
        // that could elevate permissions on Agy.
        launch_cfg.pre_args.clear();
        launch_cfg.mode = Some(AcpExecutionMode::Strict.as_str().to_owned());
        launch_cfg.model = prepared.target.model.clone();
        launch_cfg.reasoning_effort = prepared.target.reasoning_effort.clone();

        let transport = self.acp_runtime.transport();
        let spawned_res: Result<Arc<dyn canban_acp::StructuredSession>> = tokio::select! {
            biased;
            _ = prepared.cancel.cancelled() => {
                Err(anyhow::anyhow!("review_cancelled: Ask Reviewer run was cancelled"))
            }
            spawned = transport.connect(&launch_cfg) => spawned,
        };
        let session = spawned_res?;

        let _init = session.initialize(AcpInitializeParams::default()).await?;
        let mut new_params = launch_cfg.session_new_params();
        let mut meta_obj = new_params
            .meta
            .take()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        meta_obj.insert(
            "canban".to_owned(),
            json!({
                "readOnly": true,
                "reviewRunId": run_id,
                "cardId": card_id,
            }),
        );
        new_params.meta = Some(Value::Object(meta_obj));
        let new_res = session.session_new(new_params).await?;
        let provider_session_id = new_res.session_id;

        // Enforce Strict mode on the wire.
        let available_modes = new_res
            .modes
            .as_ref()
            .and_then(|v| v.get("availableModes"))
            .and_then(|v| serde_json::from_value::<Vec<canban_acp::AcpModeOption>>(v.clone()).ok())
            .unwrap_or_default();
        let mode_res = resolve_backend_mode(
            prepared.target.backend_kind,
            AcpExecutionMode::Strict,
            &available_modes,
        );
        if let Some(mode_id) = mode_res.mode_id
            && let Err(err) = session
                .session_set_mode(AcpSessionSetModeParams {
                    session_id: provider_session_id.clone(),
                    mode_id,
                })
                .await
            && !is_acp_method_not_found(&err)
        {
            let _ = err;
        }

        // Apply optional heterogeneous model/effort override.
        let available_models = new_res
            .models
            .as_ref()
            .and_then(|v| v.get("availableModels"))
            .and_then(|v| serde_json::from_value::<Vec<canban_acp::AcpModelOption>>(v.clone()).ok())
            .unwrap_or_default();
        if let Some(wire_model) = resolve_backend_model_id(
            prepared.target.backend_kind,
            prepared.target.model.as_deref(),
            prepared.target.reasoning_effort.as_deref(),
            &available_models,
        ) {
            let _ = session
                .session_set_model(AcpSessionSetModelParams {
                    session_id: provider_session_id.clone(),
                    model_id: wire_model,
                })
                .await;
        }
        if let Some(ref effort) = prepared.target.reasoning_effort {
            let _ = session.set_reasoning_effort(Some(effort.clone())).await;
        }

        let mut prompt_blocks = Vec::new();
        if !prepared.target.backend_kind.supports_system_prompt_meta() {
            prompt_blocks.push(AcpContentBlock::text(format!(
                "[System Context]\n{system_prompt}"
            )));
        }
        prompt_blocks.push(AcpContentBlock::text(user_prompt));

        let prompt_params = AcpSessionPromptParams {
            session_id: provider_session_id.clone(),
            prompt: prompt_blocks,
            meta: Some(json!({
                "canban": {
                    "readOnly": true,
                    "thread_id": format!("thread:review:{card_id}:{run_id}"),
                    "reviewRunId": run_id,
                    "cardId": card_id,
                }
            })),
        };

        self.review_runner
            .update_phase(&run_id, "inspecting", Some("Inspecting diff".to_owned()));
        self.emit("runtime", Some(card_id.clone()));

        // Drive session_prompt concurrently with the Layer 2 ReadOnlyPermissionGuard event loop
        // and deterministic Clock deadline monitoring.
        let assistant_text = Arc::new(Mutex::new(String::new()));
        let violation_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let event_session = session.clone();
        let event_cancel = prepared.cancel.clone();
        let event_text = assistant_text.clone();
        let event_violation = violation_err.clone();
        let event_run_id = run_id.clone();
        let event_card_id = card_id.clone();
        let event_server = self.self_weak.get().and_then(std::sync::Weak::upgrade);

        let pump_task = tokio::spawn(async move {
            let mut denied_writes: u32 = 0;
            while let Some(ev) = event_session.next_event().await {
                match ev {
                    AcpEvent::PermissionRequest(req) => {
                        let decision = ReadOnlyPermissionGuard::evaluate(&req.params.tool_call);
                        match decision {
                            PermissionGuardDecision::Allow => {
                                let resp = select_permission_option(&req.params.options, true);
                                let _ = req.responder.respond(resp).await;
                            }
                            PermissionGuardDecision::Deny { reason } => {
                                denied_writes = denied_writes.saturating_add(1);
                                let resp = select_permission_option(&req.params.options, false);
                                let _ = req.responder.respond(resp).await;
                                if denied_writes >= MAX_DENIED_WRITE_ATTEMPTS {
                                    *event_violation.lock().unwrap() = Some(format!(
                                        "read_only_violation: exceeded {MAX_DENIED_WRITE_ATTEMPTS} denied write attempts (last: {reason})"
                                    ));
                                    event_cancel.cancel();
                                    break;
                                }
                            }
                        }
                    }
                    AcpEvent::SessionUpdate(upd) => {
                        let kind = upd
                            .update
                            .get("sessionUpdate")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if kind == "agent_message_chunk" {
                            if let Some(txt) = upd
                                .update
                                .get("content")
                                .and_then(|c| c.get("text"))
                                .and_then(Value::as_str)
                            {
                                let mut buf = event_text.lock().unwrap();
                                if buf.len() < 256 * 1024 {
                                    buf.push_str(txt);
                                }
                            }
                        } else if kind == "tool_call"
                            && let Some(ref srv) = event_server
                            && let Some(title) = upd
                                .update
                                .get("title")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        {
                            srv.review_runner.update_phase(
                                &event_run_id,
                                "inspecting",
                                Some(title.to_owned()),
                            );
                            srv.emit("runtime", Some(event_card_id.clone()));
                        }
                    }
                    AcpEvent::Closed { .. } => break,
                    _ => {}
                }
            }
        });

        let prompt_fut = session.session_prompt(prompt_params);
        tokio::pin!(prompt_fut);

        let clock = self.platform.clock.clone();
        let timeout_fut = async {
            loop {
                let now = clock.now_ms();
                if now >= deadline_ms {
                    return;
                }
                let remaining = deadline_ms.saturating_sub(now).min(250);
                tokio::time::sleep(Duration::from_millis(remaining.max(1))).await;
            }
        };
        tokio::pin!(timeout_fut);

        let prompt_result = tokio::select! {
            biased;
            res = &mut prompt_fut => Ok(res),
            _ = prepared.cancel.cancelled() => {
                let _ = session.session_cancel(AcpSessionCancelParams {
                    session_id: provider_session_id.clone(),
                }).await;
                let _ = tokio::time::timeout(
                    Duration::from_millis(CANCEL_SETTLE_TIMEOUT_MS),
                    &mut prompt_fut,
                ).await;
                Err("cancelled")
            }
            _ = &mut timeout_fut => {
                let _ = session.session_cancel(AcpSessionCancelParams {
                    session_id: provider_session_id.clone(),
                }).await;
                Err("timed_out")
            }
        };

        pump_task.abort();
        let _ = pump_task.await;

        // Drain any buffered trailing `agent_message_chunk` events emitted right before
        // `session_prompt` settled so fast turns never drop their final JSON block.
        while let Some(ev) = session.try_next_event() {
            if let AcpEvent::SessionUpdate(upd) = ev
                && upd.update.get("sessionUpdate").and_then(Value::as_str)
                    == Some("agent_message_chunk")
                && let Some(text) = upd
                    .update
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
            {
                assistant_text.lock().unwrap().push_str(text);
            }
        }

        if let Some(violation) = violation_err.lock().unwrap().take() {
            bail!("{violation}");
        }

        match prompt_result {
            Err("timed_out") => bail!(
                "review_timed_out: reviewer '{}' exceeded {}ms timeout",
                prepared.target.author,
                prepared.req.timeout_ms
            ),
            Err(_) => bail!("review_cancelled: Ask Reviewer run was cancelled"),
            Ok(Err(err)) if is_acp_cancel_error(&err) || prepared.cancel.is_cancelled() => {
                bail!("review_cancelled: Ask Reviewer run was cancelled");
            }
            Ok(Err(err)) => return Err(err),
            Ok(Ok(_prompt_res)) => {}
        }

        // Layer 4: Mandatory pre/post WorktreeFingerprint integrity verification when Task Agent
        // was idle (ProtocolGuarded was already blocked if Task Agent was active).
        if !prepared.concurrent_task_active {
            let post_fingerprint = WorktreeFingerprint::capture(
                self.platform.exec_runner.as_ref(),
                Path::new(&prepared.cwd),
            )?;
            if post_fingerprint != prepared.pre_fingerprint {
                bail!(
                    "read_only_violation: worktree state changed during read-only review (head {} -> {}, status hash changed={})",
                    prepared.pre_fingerprint.head_sha,
                    post_fingerprint.head_sha,
                    post_fingerprint.status_porcelain_hash
                        != prepared.pre_fingerprint.status_porcelain_hash
                );
            }
        }

        // Consume in-memory staged payload (from `canban_submit_review_findings`), or fall back
        // to strict fenced JSON extraction from final assistant text.
        let payload = if let Some(staged) = self.review_runner.take_staged(&run_id) {
            staged
        } else {
            let final_text = assistant_text.lock().unwrap().clone();
            extract_fenced_findings_json(&final_text).with_context(|| {
                "malformed_findings: reviewer finished without submitting structured findings via canban_submit_review_findings or a valid ```json block"
            })?
        };

        // Commit to canonical `review-draft:{cid}` ONLY AFTER Layer 4 passes.
        let merged_draft = if prepared.req.merge_into_draft {
            let run_meta = ReviewRunMeta {
                run_id: run_id.clone(),
                reviewer_id: Some(prepared.target.reviewer_id.clone()),
                author: Some(prepared.target.author.clone()),
                verdict: payload.verdict.clone(),
                compare_sha: prepared.compare_sha.clone(),
                at: self.now_ms(),
            };
            let findings_json: Vec<Value> = payload
                .findings
                .iter()
                .map(|f| {
                    json!({
                        "path": f.path,
                        "start_line": f.start_line,
                        "end_line": f.end_line,
                        "side": f.side,
                        "severity": f.severity,
                        "body": f.body,
                        "snippet": f.snippet.as_deref().unwrap_or(""),
                        "hunk_header": f.hunk_header,
                        "author": prepared.target.author,
                        "reviewer_id": prepared.target.reviewer_id,
                        "reviewer_run_id": run_id,
                        "anchor_sha": prepared.compare_sha,
                    })
                })
                .collect();
            let merge_res = self.review_draft_merge_findings(json!({
                "card_id": card_id,
                "run_meta": run_meta,
                "replace_scope": prepared.req.replace_scope,
                "summary_append": payload.summary,
                "findings": findings_json,
            }))?;
            serde_json::from_value::<ReviewDraft>(merge_res["draft"].clone()).ok()
        } else {
            None
        };

        // Optional bounded read-only review summary artifact (for #213 step-drawer inspection).
        let artifact_path = if prepared.req.persist_artifact {
            self.write_bounded_review_artifact(&prepared, &payload)?
        } else {
            None
        };

        Ok(ReadOnlyReviewOutcome {
            run_id,
            card_id,
            reviewer_id: prepared.target.reviewer_id,
            author: prepared.target.author,
            enforcement: prepared.target.enforcement,
            compare_sha: prepared.compare_sha,
            verdict: payload.verdict,
            summary: payload.summary,
            findings: payload.findings,
            artifact_path,
            merged_draft,
        })
    }

    fn write_bounded_review_artifact(
        &self,
        prepared: &PreparedReviewRun,
        payload: &ReviewFindingsPayload,
    ) -> Result<Option<String>> {
        let dir = self
            .home
            .join("projects")
            .join(&prepared.project.id)
            .join("cards")
            .join(prepared.card.number.to_string())
            .join("reviews");
        std::fs::create_dir_all(&dir)?;
        let safe_id: String = prepared
            .run_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let file = dir.join(format!("{safe_id}.json"));
        let mut encoded = serde_json::to_vec(&json!({
            "run_id": prepared.run_id,
            "card_id": prepared.card.id,
            "reviewer_id": prepared.target.reviewer_id,
            "author": prepared.target.author,
            "enforcement": prepared.target.enforcement,
            "compare_sha": prepared.compare_sha,
            "verdict": payload.verdict,
            "summary": payload.summary,
            "findings": payload.findings,
            "at": self.now_ms(),
        }))?;
        if encoded.len() > MAX_REVIEW_ARTIFACT_BYTES {
            let truncated = serde_json::to_vec(&json!({
                "run_id": prepared.run_id,
                "card_id": prepared.card.id,
                "reviewer_id": prepared.target.reviewer_id,
                "author": prepared.target.author,
                "verdict": payload.verdict,
                "summary": payload.summary.chars().take(2048).collect::<String>(),
                "finding_count": payload.findings.len(),
                "truncated": true,
                "at": self.now_ms(),
            }))?;
            encoded = truncated;
        }
        std::fs::write(&file, encoded)?;
        Ok(Some(file.to_string_lossy().into_owned()))
    }
}

pub(crate) fn parse_and_validate_findings_payload(raw: &Value) -> Result<ReviewFindingsPayload> {
    let verdict_raw = raw
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("comment")
        .trim()
        .to_ascii_lowercase();
    let verdict = match verdict_raw.as_str() {
        "" | "comment" => "comment".to_owned(),
        "approve" => "approve".to_owned(),
        "request_changes" | "request-changes" => "request_changes".to_owned(),
        other => {
            bail!("Unsupported review verdict '{other}'; use approve, request_changes, or comment")
        }
    };
    let summary = raw
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    ensure!(
        summary.len() <= canban_types::REVIEW_DRAFT_MAX_SUMMARY_BYTES,
        "Review summary exceeds {} bytes",
        canban_types::REVIEW_DRAFT_MAX_SUMMARY_BYTES
    );

    let items = raw
        .get("findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    ensure!(
        items.len() <= MAX_REVIEW_FINDINGS_PER_RUN,
        "Review submitted {} findings; maximum is {MAX_REVIEW_FINDINGS_PER_RUN}",
        items.len()
    );

    let mut findings = Vec::with_capacity(items.len());
    for item in items {
        let raw_path = item
            .get("path")
            .and_then(Value::as_str)
            .context("Each finding requires a relative 'path'")?;
        let path = crate::review::validate_draft_comment_path(raw_path)?;
        let start_line = item
            .get("start_line")
            .or_else(|| item.get("line"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let end_line = item
            .get("end_line")
            .and_then(Value::as_u64)
            .filter(|&e| e >= start_line && start_line > 0 && e > start_line);
        let side_raw = item
            .get("side")
            .and_then(Value::as_str)
            .unwrap_or("RIGHT")
            .trim()
            .to_ascii_uppercase();
        let side = match side_raw.as_str() {
            "" | "RIGHT" => "RIGHT".to_owned(),
            "LEFT" => "LEFT".to_owned(),
            other => bail!("Invalid finding side '{other}'; expected LEFT or RIGHT"),
        };
        let sev_raw = item
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("nit")
            .trim()
            .to_ascii_lowercase();
        let severity = match sev_raw.as_str() {
            "blocker" => ReviewSeverity::Blocker,
            "nit" | "" => ReviewSeverity::Nit,
            other => bail!("Invalid finding severity '{other}'; expected blocker or nit"),
        };
        let body = item
            .get("body")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Each finding requires a non-empty 'body'")?
            .to_owned();
        ensure!(
            body.len() <= canban_types::REVIEW_DRAFT_MAX_BODY_BYTES,
            "Finding body exceeds {} bytes",
            canban_types::REVIEW_DRAFT_MAX_BODY_BYTES
        );
        let snippet = item
            .get("snippet")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let capped: String = s
                    .chars()
                    .take(canban_types::REVIEW_DRAFT_MAX_SNIPPET_BYTES)
                    .collect();
                capped
            });
        let hunk_header = item
            .get("hunk_header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        findings.push(ReviewFindingInput {
            path,
            start_line,
            end_line,
            side,
            severity,
            body,
            snippet,
            hunk_header,
        });
    }

    Ok(ReviewFindingsPayload {
        verdict,
        summary,
        findings,
    })
}

/// Deterministic fallback parser extracting the last fenced ```` ```json ```` block matching
/// [`ReviewFindingsPayload`].
pub(crate) fn extract_fenced_findings_json(text: &str) -> Result<ReviewFindingsPayload> {
    let mut candidate: Option<&str> = None;
    let mut rest = text;
    while let Some(idx) = rest.find("```json") {
        let after = &rest[idx + 7..];
        if let Some(end) = after.find("```") {
            candidate = Some(after[..end].trim());
            rest = &after[end + 3..];
        } else {
            break;
        }
    }
    let raw_str = candidate.context("No fenced ```json review block found in reviewer output")?;
    let val: Value = serde_json::from_str(raw_str).context("Invalid JSON in reviewer output")?;
    parse_and_validate_findings_payload(&val)
}

fn build_readonly_review_system_prompt(prepared: &PreparedReviewRun) -> String {
    let mut parts = Vec::new();
    if let Some(ref bot_prompt) = prepared.target.bot_system_prompt {
        parts.push(bot_prompt.clone());
    }
    parts.push(
        "You are an independent, read-only code reviewer.\n\
         Rules:\n\
         - NEVER modify files, stage changes, commit, or run mutating commands.\n\
         - Inspect the diff and surrounding context thoroughly for bugs, regressions, security, concurrency, and correctness issues.\n\
         - Submit your structured review via `canban_submit_review_findings` with `verdict` (`approve` | `request_changes` | `comment`), `summary`, and line-anchored `findings` (`path`, `start_line`, optional `end_line`, `side`: `RIGHT`|`LEFT`, `severity`: `blocker`|`nit`, `body`, optional `snippet`).\n\
         - If you cannot invoke MCP tools, conclude your response with a single fenced ```json block matching the exact same schema."
            .to_owned(),
    );
    parts.join("\n\n")
}

fn build_readonly_review_user_prompt(prepared: &PreparedReviewRun) -> String {
    let sha = prepared.compare_sha.as_deref().unwrap_or("HEAD");
    let mut out = format!(
        "Review Task #{}: {}\nRepository worktree: `{}`\nCompare: `{}...{}` (head `{}`)\n",
        prepared.card.number,
        prepared.card.title,
        prepared.cwd,
        prepared.base_ref,
        prepared.compare_ref,
        sha
    );
    if let Some(ref focus) = prepared.req.focus
        && !focus.trim().is_empty()
    {
        out.push_str(&format!("\nFocus areas:\n{}\n", focus.trim()));
    }
    out.push_str("\nInspect the changes and call `canban_submit_review_findings` when finished.");
    out
}
