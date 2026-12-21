//! Read-only, deterministic Antigravity (`agy`) swarm observation source and pure JSON/JSONL parsers.
//!
//! Reads `<appData>/brain/<provider_session_id>/.system_generated/swarm/{swarm.json,members.json,board.jsonl,plan.json}`
//! and `<appData>/brain/<worker_conversation_id>/.system_generated/logs/transcript.jsonl` strictly
//! read-only, with path-traversal validation, torn trailing JSONL resilience, bounded/redacted
//! transcript pagination, and zero wall-clock calls (honoring explicit `now_ms`).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use canban_types::{
    AgentRunStatus, ChildTranscriptItem, MAX_SWARM_ACTIVITY_CHARS, MAX_SWARM_TITLE_CHARS,
    SwarmPlanStep, SwarmStatus, truncate_bounded_chars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::orchestration::{
    ObservedSwarmBoardMessage, ObservedSwarmMember, ObservedSwarmSnapshot,
    ObservedWorkerTranscriptPage, SwarmObservationSource,
};

/// Maximum number of `SwarmPlanStep` entries returned from `plan.json`.
pub const MAX_AGY_PLAN_STEPS: usize = 64;

/// Maximum character length for a single tool/generic worker transcript item's `text` body.
pub const MAX_TRANSCRIPT_TEXT_CHARS: usize = 2048;

/// Maximum character length for a prose worker transcript item's `text` body
/// (`user_input`, `system_message`, `planner_response`, `agent_message`, `user_message`).
pub const MAX_TRANSCRIPT_PROSE_CHARS: usize = 16_384;

/// Maximum character length for a worker transcript item's redacted `payload["thinking"]`.
pub const MAX_TRANSCRIPT_THINKING_CHARS: usize = 8_192;

/// Maximum character length for a single worker transcript item's `detail` line.
pub const MAX_TRANSCRIPT_DETAIL_CHARS: usize = 256;

/// Maximum number of tool calls preserved in `payload["tool_calls"]` and `payload["tool_call_details"]`.
const MAX_TOOL_CALL_DETAILS: usize = 16;

/// Maximum character length for a single string value inside `payload["tool_call_details"][].args`.
const MAX_TOOL_ARG_STRING_CHARS: usize = 512;

/// Maximum nesting depth for `payload["tool_call_details"][].args`.
const MAX_TOOL_ARG_DEPTH: usize = 4;

/// Maximum keys per object or elements per array inside `payload["tool_call_details"][].args`.
const MAX_TOOL_ARG_CONTAINER_LEN: usize = 16;

/// Maximum byte budget read from a single sidecar JSON file (`swarm.json`, `members.json`, `plan.json`).
const MAX_META_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum byte budget read from `board.jsonl` or `transcript.jsonl` in one read pass.
const MAX_JSONL_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum allowed length for a session/conversation ID path segment.
const MAX_SESSION_ID_BYTES: usize = 256;

/// Validates that a session or worker conversation ID is a single safe path component with no
/// traversal (`..`, `.`), separators (`/`, `\`), drive prefixes (`:`), or control characters.
pub fn validate_safe_session_id(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        bail!("invalid empty or whitespace-padded session id");
    }
    if trimmed.len() > MAX_SESSION_ID_BYTES {
        bail!("session id exceeds maximum length ({MAX_SESSION_ID_BYTES} bytes)");
    }
    if trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_control)
    {
        bail!("invalid session id containing unsafe path characters");
    }
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed),
        _ => bail!("session id must be a single normal path segment"),
    }
}

/// Returns the first non-empty trimmed string found under any of `keys` on `val`.
fn opt_trimmed_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| {
        val.get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

/// Returns `true` when `backend_kind` refers to the Antigravity (`agy`) runtime.
pub fn is_agy_backend(backend_kind: &str) -> bool {
    let key = backend_kind.trim();
    let key = key.strip_prefix("herdr:").unwrap_or(key);
    matches!(key.to_ascii_lowercase().as_str(), "agy" | "antigravity")
}

/// Parsed metadata from `.system_generated/swarm/swarm.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgySwarmMeta {
    #[serde(default)]
    pub version: Option<u32>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub swarm_id: String,
    #[serde(default)]
    pub created_at: Option<String>,
}

/// Parsed member entry from `.system_generated/swarm/members.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgyMemberRaw {
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub desired_state: Option<String>,
    #[serde(default)]
    pub desired_model: Option<String>,
    #[serde(default)]
    pub applied_model: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub workspace_mode: Option<String>,
    #[serde(default)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub workspace: Option<Value>,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub wake_mode: Option<String>,
    #[serde(default)]
    pub wait_since: u64,
    #[serde(default)]
    pub last_read_seq: u64,
    #[serde(default)]
    pub last_nudged_seq: u64,
    #[serde(default)]
    pub last_park_blocked_seq: u64,
    #[serde(default)]
    pub killed: bool,
}

#[derive(Deserialize)]
struct AgyMembersFileRaw {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    members: BTreeMap<String, AgyMemberRaw>,
}

/// Result of parsing `members.json` deterministically into a sorted `BTreeMap` roster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyMembersParseResult {
    pub title: Option<String>,
    pub raw_members: BTreeMap<String, AgyMemberRaw>,
    pub members: Vec<ObservedSwarmMember>,
    pub inferred_status: SwarmStatus,
}

impl Default for AgyMembersParseResult {
    fn default() -> Self {
        Self {
            title: None,
            raw_members: BTreeMap::new(),
            members: Vec::new(),
            inferred_status: SwarmStatus::Waiting,
        }
    }
}

/// Result of parsing `board.jsonl` incrementally with torn trailing line resilience.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgyBoardParseResult {
    pub messages: Vec<ObservedSwarmBoardMessage>,
    pub head_seq: u64,
    pub torn_lines_skipped: usize,
}

/// Result of parsing `plan.json` into bounded plan steps and goal metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgyPlanParseResult {
    pub goal_title: Option<String>,
    pub goal_line: Option<String>,
    pub steps: Vec<SwarmPlanStep>,
}

/// Parses `.system_generated/swarm/swarm.json`.
pub fn parse_agy_swarm_meta(raw: &str) -> Result<AgySwarmMeta> {
    let meta: AgySwarmMeta =
        serde_json::from_str(raw.trim()).context("invalid agy swarm.json payload")?;
    Ok(meta)
}

/// Maps `agy` `members.json` fields (`killed`, `phase`, `desired_state`, `wake_mode`)
/// deterministically into Canban's canonical [`AgentRunStatus`].
pub fn map_agy_member_status(member: &AgyMemberRaw) -> AgentRunStatus {
    let phase = member
        .phase
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let desired = member
        .desired_state
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let wake = member
        .wake_mode
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if member.killed || phase == "KILLED" || desired == "KILLED" {
        return AgentRunStatus::Cancelled;
    }
    if phase == "STOPPED" || desired == "STOPPED" {
        return AgentRunStatus::Stopped;
    }
    if matches!(phase.as_str(), "FAILED" | "ERROR" | "ERRORED") {
        return AgentRunStatus::Failed;
    }
    if matches!(phase.as_str(), "COMPLETED" | "DONE") {
        return AgentRunStatus::Completed;
    }
    match wake.as_str() {
        "working" => AgentRunStatus::Running,
        "mentions" | "all" | "waiting" | "idle" | "parked" => AgentRunStatus::Waiting,
        _ => {
            if phase == "RUNNING" {
                AgentRunStatus::Running
            } else if !phase.is_empty() {
                AgentRunStatus::from_str_lossy(&phase)
            } else {
                AgentRunStatus::Waiting
            }
        }
    }
}

fn infer_swarm_status(members: &[ObservedSwarmMember]) -> SwarmStatus {
    if members.is_empty() {
        return SwarmStatus::Waiting;
    }
    let workers: Vec<&ObservedSwarmMember> = members
        .iter()
        .filter(|m| m.role.as_deref() != Some("coordinator"))
        .collect();
    let pool: &[&ObservedSwarmMember] = if workers.is_empty() {
        &members.iter().collect::<Vec<_>>()
    } else {
        &workers
    };

    if pool.iter().any(|m| {
        matches!(
            m.status,
            AgentRunStatus::Running
                | AgentRunStatus::PendingInit
                | AgentRunStatus::WaitingPermission
        )
    }) {
        return SwarmStatus::Active;
    }
    if pool.iter().any(|m| m.status == AgentRunStatus::Waiting) {
        return SwarmStatus::Waiting;
    }
    if pool.iter().any(|m| m.status == AgentRunStatus::Failed) {
        return SwarmStatus::Failed;
    }
    if pool.iter().all(|m| m.status == AgentRunStatus::Completed) {
        return SwarmStatus::Completed;
    }
    if pool.iter().all(|m| m.status == AgentRunStatus::Cancelled) {
        return SwarmStatus::Cancelled;
    }
    if pool.iter().any(|m| m.status == AgentRunStatus::Completed)
        && pool
            .iter()
            .all(|m| m.status.is_terminal() || m.status == AgentRunStatus::Stopped)
    {
        return SwarmStatus::Completed;
    }
    if pool.iter().all(|m| m.status == AgentRunStatus::Stopped) {
        return SwarmStatus::Waiting;
    }
    SwarmStatus::Active
}

fn format_member_activity(raw: &AgyMemberRaw) -> Option<String> {
    let mut segments: Vec<String> = Vec::new();
    if let Some(ws) = raw
        .workspace_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("inherit"))
    {
        segments.push(format!("ws:{ws}"));
    }
    if raw.last_read_seq > 0 {
        segments.push(format!("seq #{}", raw.last_read_seq));
    }
    if segments.is_empty() {
        None
    } else {
        Some(truncate_bounded_chars(
            &segments.join(" · "),
            MAX_SWARM_ACTIVITY_CHARS,
        ))
    }
}

/// Parses `.system_generated/swarm/members.json` deterministically into a sorted `BTreeMap` roster.
pub fn parse_agy_members(raw: &str) -> Result<AgyMembersParseResult> {
    let parsed: AgyMembersFileRaw =
        serde_json::from_str(raw.trim()).context("invalid agy members.json payload")?;
    let title = parsed
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_bounded_chars(s, MAX_SWARM_TITLE_CHARS));

    let mut members = Vec::with_capacity(parsed.members.len());
    for (name, m) in &parsed.members {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let status = map_agy_member_status(m);
        let model = m
            .applied_model
            .as_deref()
            .or(m.model.as_deref())
            .or(m.desired_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let child_session_id = m
            .conversation_id
            .as_deref()
            .and_then(|cid| validate_safe_session_id(cid.trim()).ok())
            .map(str::to_owned);
        let role = m
            .role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let raw_workspace_str = m
            .workspace
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let workspace_mode = m
            .workspace_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                raw_workspace_str.filter(|s| {
                    s.eq_ignore_ascii_case("inherit")
                        || s.eq_ignore_ascii_case("share")
                        || s.eq_ignore_ascii_case("branch")
                })
            })
            .map(str::to_owned);
        let workspace_path = m
            .workspace_path
            .as_deref()
            .or(m.worktree_path.as_deref())
            .or_else(|| raw_workspace_str.filter(|s| std::path::Path::new(s).is_absolute()))
            .or_else(|| {
                m.workspace
                    .as_ref()
                    .and_then(|v| opt_trimmed_str(v, &["path", "root", "directory", "dir"]))
            })
            .map(str::trim)
            .filter(|s| !s.is_empty() && std::path::Path::new(s).is_absolute())
            .map(str::to_owned);
        let has_transcript = child_session_id.is_some();
        members.push(ObservedSwarmMember {
            name: trimmed_name.to_owned(),
            role,
            model,
            status,
            child_session_id,
            latest_activity: format_member_activity(m),
            task: None,
            error: None,
            workspace_path,
            workspace_mode,
            has_transcript,
        });
    }

    let inferred_status = infer_swarm_status(&members);
    Ok(AgyMembersParseResult {
        title,
        raw_members: parsed.members,
        members,
        inferred_status,
    })
}

/// Extracts unique `@mention` tokens from `text` in deterministic sorted order.
pub fn extract_mentions_from_text(text: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'-'
                        || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end > start {
                    set.insert(text[start..end].to_owned());
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    set.into_iter().collect()
}

/// Pure, deterministic Gregorian civil-date-to-epoch-ms parser supporting RFC3339
/// (`2026-12-17T11:32:21Z`, `2026-12-17T19:32:21+08:00`) and `agy` board datetime
/// (`2026-12-17 19:32:21`). Zero wall-clock calls.
pub fn parse_timestamp_to_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !(bytes[10] == b'T' || bytes[10] == b't' || bytes[10] == b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    let second: u32 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        let frac = &after_dot[..digits_len];
        if !frac.is_empty() {
            let mut scaled = String::with_capacity(3);
            for ch in frac.chars().take(3) {
                scaled.push(ch);
            }
            while scaled.len() < 3 {
                scaled.push('0');
            }
            millis = scaled.parse().ok()?;
        }
        rest = &after_dot[digits_len..];
    }

    let mut tz_offset_secs: i64 = 0;
    if let Some(sign) = rest.as_bytes().first().copied()
        && (sign == b'+' || sign == b'-')
        && rest.len() >= 6
        && rest.as_bytes()[3] == b':'
    {
        let tz_h: i64 = rest.get(1..3)?.parse().ok()?;
        let tz_m: i64 = rest.get(4..6)?.parse().ok()?;
        if tz_h <= 23 && tz_m <= 59 {
            let total = tz_h * 3600 + tz_m * 60;
            tz_offset_secs = if sign == b'+' { total } else { -total };
        }
    }

    // Howard Hinnant's civil-from-days inverse (`days_from_civil`), exact for proleptic Gregorian.
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;

    let secs = days_since_epoch * 86_400
        + i64::from(hour) * 3_600
        + i64::from(minute) * 60
        + i64::from(second)
        - tz_offset_secs;
    let total_ms = secs.checked_mul(1_000)?.checked_add(millis)?;
    u64::try_from(total_ms).ok()
}

fn parse_json_timestamp_ms(val: Option<&Value>, fallback_now_ms: u64) -> u64 {
    let Some(v) = val else {
        return fallback_now_ms;
    };
    if let Some(n) = v.as_u64() {
        // Treat small epoch numbers (< 10^11) as seconds, larger as milliseconds.
        return if n > 0 && n < 100_000_000_000 {
            n.saturating_mul(1_000)
        } else if n > 0 {
            n
        } else {
            fallback_now_ms
        };
    }
    if let Some(s) = v.as_str()
        && let Some(ms) = parse_timestamp_to_ms(s)
    {
        return ms;
    }
    fallback_now_ms
}

/// Parses `.system_generated/swarm/board.jsonl` incrementally after `after_board_seq`.
///
/// Resilient to torn trailing JSONL lines: incomplete or corrupt trailing lines are silently
/// skipped without crashing and without advancing `head_seq` past them, so the next poll picks up
/// the completed line cleanly with zero lost seqs and zero duplicates.
pub fn parse_agy_board_jsonl(
    raw: &str,
    after_board_seq: u64,
    fallback_now_ms: u64,
) -> AgyBoardParseResult {
    let mut by_seq: BTreeMap<u64, ObservedSwarmBoardMessage> = BTreeMap::new();
    let mut head_seq = after_board_seq;
    let mut torn_lines_skipped = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            // Silently skip torn/partial JSONL line without advancing head_seq past it.
            torn_lines_skipped += 1;
            continue;
        };
        let Some(seq) = val
            .get("seq")
            .or_else(|| val.get("sequence"))
            .and_then(Value::as_u64)
            .filter(|s| *s > 0)
        else {
            torn_lines_skipped += 1;
            continue;
        };
        if seq > head_seq {
            head_seq = seq;
        }
        if seq <= after_board_seq {
            continue;
        }
        let sender = opt_trimmed_str(&val, &["agent", "sender"])
            .unwrap_or("agent")
            .to_owned();
        let kind = opt_trimmed_str(&val, &["kind"])
            .unwrap_or("post")
            .to_owned();
        let text = val
            .get("text")
            .or_else(|| val.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mentions = val
            .get("mentions")
            .and_then(Value::as_array)
            .map(|arr| {
                let set: BTreeSet<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                set.into_iter().collect()
            })
            .unwrap_or_else(|| extract_mentions_from_text(&text));
        let created_at = parse_json_timestamp_ms(
            val.get("time")
                .or_else(|| val.get("created_at"))
                .or_else(|| val.get("timestamp_ms")),
            fallback_now_ms,
        );

        by_seq.entry(seq).or_insert(ObservedSwarmBoardMessage {
            seq,
            sender,
            kind,
            mentions,
            text,
            created_at,
        });
    }

    AgyBoardParseResult {
        messages: by_seq.into_values().collect(),
        head_seq,
        torn_lines_skipped,
    }
}

fn status_from_member_state(status: AgentRunStatus) -> &'static str {
    match status {
        AgentRunStatus::Completed | AgentRunStatus::Cancelled => "completed",
        AgentRunStatus::Failed => "failed",
        AgentRunStatus::Running
        | AgentRunStatus::PendingInit
        | AgentRunStatus::WaitingPermission => "in_progress",
        AgentRunStatus::Waiting | AgentRunStatus::Stopped | AgentRunStatus::Delegated => "pending",
    }
}

/// Parses `.system_generated/swarm/plan.json` (`goal.title`, `goal.line`, `threads` / `tasks`)
/// into bounded [`SwarmPlanStep`]s.
pub fn parse_agy_plan_json(
    raw: &str,
    member_statuses: Option<&BTreeMap<String, AgentRunStatus>>,
) -> Result<AgyPlanParseResult> {
    let val: Value = serde_json::from_str(raw.trim()).context("invalid agy plan.json payload")?;
    let goal_title = val
        .get("goal")
        .and_then(|g| {
            g.get("title")
                .and_then(Value::as_str)
                .or_else(|| g.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_bounded_chars(s, MAX_SWARM_TITLE_CHARS));
    let goal_line = val
        .get("goal")
        .and_then(|g| opt_trimmed_str(g, &["line"]))
        .map(|s| truncate_bounded_chars(s, MAX_SWARM_TITLE_CHARS));

    let mut steps: Vec<SwarmPlanStep> = Vec::new();
    let mut covered_tasks: BTreeSet<String> = BTreeSet::new();

    // Index `tasks` map (sorted deterministically via BTreeMap).
    let mut task_map: BTreeMap<String, &Value> = BTreeMap::new();
    if let Some(obj) = val.get("tasks").and_then(Value::as_object) {
        for (k, v) in obj {
            let key = k.trim();
            if !key.is_empty() {
                task_map.insert(key.to_owned(), v);
            }
        }
    }

    // 1. Parse `threads` array if present, linking associated task owners/statuses.
    if let Some(threads) = val.get("threads").and_then(Value::as_array) {
        for thread in threads {
            if steps.len() >= MAX_AGY_PLAN_STEPS {
                break;
            }
            let id = opt_trimmed_str(thread, &["id"]).map(str::to_owned);
            let Some(label_raw) = opt_trimmed_str(thread, &["title", "goal", "name"]) else {
                continue;
            };
            let thread_tasks: Vec<String> = thread
                .get("tasks")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            for t in &thread_tasks {
                covered_tasks.insert(t.clone());
            }
            let owner = opt_trimmed_str(thread, &["owner"])
                .map(str::to_owned)
                .or_else(|| thread_tasks.first().cloned());
            let status = opt_trimmed_str(thread, &["status"])
                .map(str::to_owned)
                .or_else(|| {
                    owner
                        .as_deref()
                        .and_then(|o| member_statuses.and_then(|m| m.get(o)))
                        .map(|st| status_from_member_state(*st).to_owned())
                })
                .unwrap_or_else(|| "pending".to_owned());
            steps.push(SwarmPlanStep {
                id,
                label: truncate_bounded_chars(label_raw, MAX_SWARM_TITLE_CHARS),
                status,
                owner,
            });
        }
    }

    // 2. Parse remaining `tasks` entries not already represented by `threads`.
    for (task_key, task_val) in &task_map {
        if steps.len() >= MAX_AGY_PLAN_STEPS {
            break;
        }
        if covered_tasks.contains(task_key) {
            continue;
        }
        let (label_raw, explicit_status, explicit_owner) = if let Some(s) = task_val.as_str() {
            (s.trim(), None, None)
        } else if task_val.is_object() {
            let lbl = opt_trimmed_str(task_val, &["title", "label", "description", "goal"])
                .unwrap_or(task_key.as_str());
            let st = opt_trimmed_str(task_val, &["status"]).map(str::to_owned);
            let ow = opt_trimmed_str(task_val, &["owner", "assignee"]).map(str::to_owned);
            (lbl, st, ow)
        } else {
            (task_key.as_str(), None, None)
        };
        if label_raw.is_empty() {
            continue;
        }
        let owner = explicit_owner.or_else(|| Some(task_key.clone()));
        let status = explicit_status
            .or_else(|| {
                owner
                    .as_deref()
                    .and_then(|o| member_statuses.and_then(|m| m.get(o)))
                    .map(|st| status_from_member_state(*st).to_owned())
            })
            .unwrap_or_else(|| "pending".to_owned());
        steps.push(SwarmPlanStep {
            id: Some(task_key.clone()),
            label: truncate_bounded_chars(label_raw, MAX_SWARM_TITLE_CHARS),
            status,
            owner,
        });
    }

    // 3. Fallback to explicit `steps` array if neither `threads` nor `tasks` populated steps.
    if steps.is_empty()
        && let Some(arr) = val.get("steps").and_then(Value::as_array)
    {
        for item in arr.iter().take(MAX_AGY_PLAN_STEPS) {
            let Some(label_raw) = opt_trimmed_str(item, &["label", "title", "content"]) else {
                continue;
            };
            steps.push(SwarmPlanStep {
                id: opt_trimmed_str(item, &["id"]).map(str::to_owned),
                label: truncate_bounded_chars(label_raw, MAX_SWARM_TITLE_CHARS),
                status: opt_trimmed_str(item, &["status"])
                    .unwrap_or("pending")
                    .to_owned(),
                owner: opt_trimmed_str(item, &["owner", "assignee"]).map(str::to_owned),
            });
        }
    }

    Ok(AgyPlanParseResult {
        goal_title,
        goal_line,
        steps,
    })
}

fn redact_pem_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(begin_pos) = rest.find("-----BEGIN ") {
        let after_begin = &rest[begin_pos..];
        let Some(header_end_rel) = after_begin.find("-----") else {
            out.push_str(rest);
            return out;
        };
        let header_line_end = after_begin[header_end_rel + 5..]
            .find("-----")
            .map(|p| header_end_rel + 5 + p + 5);
        let Some(header_end) = header_line_end else {
            out.push_str(rest);
            return out;
        };
        let header = &after_begin[..header_end];
        if !header.contains("PRIVATE KEY") {
            out.push_str(&rest[..begin_pos + header_end]);
            rest = &rest[begin_pos + header_end..];
            continue;
        }
        out.push_str(&rest[..begin_pos]);
        out.push_str("[REDACTED PEM PRIVATE KEY]");
        let body = &after_begin[header_end..];
        if let Some(end_marker_pos) = body.find("-----END ")
            && let Some(end_tail) = body[end_marker_pos + 9..].find("-----")
        {
            rest = &body[end_marker_pos + 9 + end_tail + 5..];
        } else {
            // Unclosed/truncated PEM block: redact through end of line/string.
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn is_secret_value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'+' | b'=')
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_next_token_prefix(src: &str, prefix: &str, start_from: usize) -> Option<(usize, usize)> {
    let mut from = start_from;
    while from < src.len()
        && let Some(rel) = src[from..].find(prefix)
    {
        let pos = from + rel;
        let after = pos + prefix.len();
        let token_len = src[after..]
            .bytes()
            .take_while(|b| is_secret_value_byte(*b))
            .count();
        if token_len >= 8 {
            return Some((pos, after + token_len));
        }
        from = after;
    }
    None
}

fn find_next_auth_scheme(
    src: &str,
    lower: &str,
    scheme: &str,
    start_from: usize,
) -> Option<(usize, usize)> {
    let mut from = start_from;
    while from < lower.len()
        && let Some(rel) = lower[from..].find(scheme)
    {
        let pos = from + rel;
        let after = pos + scheme.len();
        let token_len = src[after..]
            .bytes()
            .take_while(|b| is_secret_value_byte(*b))
            .count();
        if token_len >= 8 {
            return Some((after, after + token_len));
        }
        from = after;
    }
    None
}

fn find_next_kv_secret_for_suffix(
    src: &str,
    upper: &str,
    suffix: &str,
    start_from: usize,
) -> Option<(usize, usize)> {
    let bytes = upper.as_bytes();
    let mut from = start_from;
    while from < upper.len()
        && let Some(rel) = upper[from..].find(suffix)
    {
        let match_pos = from + rel;
        let eq_end = match_pos + suffix.len();
        // Ensure suffix is preceded by start-of-string, non-ident, or `_` (for `*_API_KEY=`).
        let valid_boundary =
            match_pos == 0 || !is_ident_byte(bytes[match_pos - 1]) || bytes[match_pos - 1] == b'_';
        if valid_boundary {
            let val_len = src[eq_end..]
                .bytes()
                .take_while(|b| is_secret_value_byte(*b))
                .count();
            if val_len >= 8 {
                return Some((eq_end, eq_end + val_len));
            }
        }
        from = eq_end;
    }
    None
}

/// Linearly scans `src` starting at `start_from` for JSON-style `"sensitive_key": "value"`,
/// `"sensitive_key": 12345`, or escaped `\"sensitive_key\": \"value\"` pairs.
fn find_next_json_secret(src: &str, start_from: usize) -> Option<(usize, usize)> {
    let bytes = src.as_bytes();
    let mut from = start_from;
    while from < bytes.len()
        && let Some(rel) = bytes[from..].iter().position(|&b| b == b'"')
    {
        let q1 = from + rel;
        let escaped = q1 > 0 && bytes[q1 - 1] == b'\\';
        let key_start = q1 + 1;
        let search_limit = bytes.len().min(key_start.saturating_add(96));
        let Some(q2_rel) = bytes[key_start..search_limit]
            .iter()
            .position(|&b| b == b'"')
        else {
            from = key_start;
            continue;
        };
        let q2 = key_start + q2_rel;
        if bytes[key_start..q2].contains(&b'\n') {
            from = q2;
            continue;
        }
        let key_end = if escaped && q2 > key_start && bytes[q2 - 1] == b'\\' {
            q2 - 1
        } else {
            q2
        };
        let key_slice = &src[key_start..key_end];
        let mut p = q2 + 1;
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if p >= bytes.len() || bytes[p] != b':' {
            from = q2;
            continue;
        }
        p += 1;
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if !is_sensitive_arg_key(key_slice) || p >= bytes.len() {
            from = p;
            continue;
        }

        // Case 1: escaped JSON string value `\"...\"`
        if escaped && p + 1 < bytes.len() && bytes[p] == b'\\' && bytes[p + 1] == b'"' {
            let val_start = p + 2;
            let mut cur = val_start;
            let mut val_end = None;
            while cur < bytes.len() {
                if bytes[cur] == b'\\' && cur + 1 < bytes.len() && bytes[cur + 1] == b'"' {
                    val_end = Some(cur);
                    break;
                }
                if bytes[cur] == b'\n' {
                    break;
                }
                cur += 1;
            }
            if let Some(end) = val_end {
                let content = &src[val_start..end];
                if !content.trim().is_empty() && content != "[REDACTED]" {
                    return Some((val_start, end));
                }
                from = end + 2;
                continue;
            }
            from = val_start;
            continue;
        }

        // Case 2: normal JSON string value `"..."`
        if bytes[p] == b'"' {
            let val_start = p + 1;
            let mut cur = val_start;
            let mut val_end = None;
            while cur < bytes.len() {
                if bytes[cur] == b'\\' {
                    cur += 1;
                    if cur < bytes.len() && bytes[cur].is_ascii() {
                        cur += 1;
                    }
                    continue;
                }
                if bytes[cur] == b'"' {
                    val_end = Some(cur);
                    break;
                }
                if bytes[cur] == b'\n' {
                    break;
                }
                cur += 1;
            }
            if let Some(end) = val_end {
                let content = &src[val_start..end];
                if !content.trim().is_empty() && content != "[REDACTED]" {
                    return Some((val_start, end));
                }
                from = end + 1;
                continue;
            }
            from = val_start;
            continue;
        }

        // Case 3: JSON numeric value (e.g. `"password": 12345678`)
        if bytes[p].is_ascii_digit()
            || (bytes[p] == b'-' && bytes.get(p + 1).is_some_and(u8::is_ascii_digit))
        {
            let val_start = p;
            let mut end = p + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_digit()
                    || matches!(bytes[end], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                end += 1;
            }
            return Some((val_start, end));
        }

        from = p;
    }
    None
}

/// Redacts common bearer/basic/API/PEM/env/JSON secret patterns in worker transcript text in
/// strictly linear $O(N)$ time (single pre-computed case-folded pass with cached per-pattern
/// cursors and zero per-match allocations) so secrets never leak through transcript RPCs.
pub fn redact_transcript_text(raw: &str) -> String {
    const TOKEN_PREFIXES: &[&str] = &[
        "AIza",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "sk-",
        "xoxb-",
        "xoxp-",
        "AKIA",
    ];
    const AUTH_SCHEMES: &[&str] = &["bearer ", "basic "];
    const KV_SUFFIXES: &[&str] = &[
        "CANBAN_MCP_TOKEN=",
        "API_KEY=",
        "SECRET_KEY=",
        "ACCESS_TOKEN=",
        "AUTH_TOKEN=",
        "PRIVATE_KEY=",
        "CLIENT_SECRET=",
        "PASSWORD=",
        "TOKEN=",
        "SECRET=",
    ];

    let pem_redacted = redact_pem_blocks(raw);
    let src = pem_redacted.as_str();
    let lower = src.to_ascii_lowercase();
    let upper = src.to_ascii_uppercase();
    let mut out = String::with_capacity(src.len());

    let mut token_hits: [Option<Option<(usize, usize)>>; 11] = [None; 11];
    let mut auth_hits: [Option<Option<(usize, usize)>>; 2] = [None; 2];
    let mut kv_hits: [Option<Option<(usize, usize)>>; 10] = [None; 10];
    let mut json_hit: Option<Option<(usize, usize)>> = None;

    let mut cursor = 0usize;
    while cursor < src.len() {
        let mut earliest: Option<(usize, usize)> = None;
        let mut consider = |cand: Option<(usize, usize)>| {
            if let Some(c) = cand
                && earliest.is_none_or(|best| c.0 < best.0 || (c.0 == best.0 && c.1 > best.1))
            {
                earliest = Some(c);
            }
        };

        for (i, &prefix) in TOKEN_PREFIXES.iter().enumerate() {
            let needs_search = match token_hits[i] {
                None => true,
                Some(Some((start, _))) => start < cursor,
                Some(None) => false,
            };
            if needs_search {
                token_hits[i] = Some(find_next_token_prefix(src, prefix, cursor));
            }
            consider(token_hits[i].flatten());
        }

        for (i, &scheme) in AUTH_SCHEMES.iter().enumerate() {
            let needs_search = match auth_hits[i] {
                None => true,
                Some(Some((start, _))) => start < cursor,
                Some(None) => false,
            };
            if needs_search {
                auth_hits[i] = Some(find_next_auth_scheme(src, &lower, scheme, cursor));
            }
            consider(auth_hits[i].flatten());
        }

        for (i, &suffix) in KV_SUFFIXES.iter().enumerate() {
            let needs_search = match kv_hits[i] {
                None => true,
                Some(Some((start, _))) => start < cursor,
                Some(None) => false,
            };
            if needs_search {
                kv_hits[i] = Some(find_next_kv_secret_for_suffix(src, &upper, suffix, cursor));
            }
            consider(kv_hits[i].flatten());
        }

        let needs_json_search = match json_hit {
            None => true,
            Some(Some((start, _))) => start < cursor,
            Some(None) => false,
        };
        if needs_json_search {
            json_hit = Some(find_next_json_secret(src, cursor));
        }
        consider(json_hit.flatten());

        let Some((redact_start, redact_end)) = earliest else {
            out.push_str(&src[cursor..]);
            break;
        };
        out.push_str(&src[cursor..redact_start]);
        out.push_str("[REDACTED]");
        cursor = redact_end;
    }
    out
}

/// Bounds raw text to a generous UTF-8-safe prefix before running secret redaction so giant
/// multi-MB JSONL fields cannot cause excessive allocation/scanning before final truncation.
fn slice_pre_redaction_prefix(raw: &str, max_chars: usize) -> &str {
    let budget_chars = max_chars
        .saturating_mul(4)
        .max(max_chars.saturating_add(4096));
    if raw.len() <= budget_chars {
        return raw;
    }
    let Some((mut cut_byte, _)) = raw.char_indices().nth(budget_chars) else {
        return raw;
    };
    let prefix_so_far = &raw[..cut_byte];
    if let Some(begin_pos) = prefix_so_far.rfind("-----BEGIN ")
        && !prefix_so_far[begin_pos..].contains("-----END ")
    {
        let tail = &raw[cut_byte..];
        if let Some(end_pos) = tail.find("-----END ")
            && end_pos <= 16_384
            && let Some(end_tail) = tail[end_pos + 9..].find("-----")
        {
            let candidate = cut_byte + end_pos + 9 + end_tail + 5;
            if raw.is_char_boundary(candidate) {
                return &raw[..candidate];
            }
        }
    }
    let max_ext = raw.len().min(cut_byte.saturating_add(256));
    while cut_byte < max_ext {
        let Some(ch) = raw[cut_byte..].chars().next() else {
            break;
        };
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | ',' | '}' | ']' | ';') {
            break;
        }
        cut_byte += ch.len_utf8();
    }
    &raw[..cut_byte]
}

fn redact_and_bound_text(raw: &str, max_chars: usize) -> String {
    let bounded_input = slice_pre_redaction_prefix(raw, max_chars);
    let redacted = redact_transcript_text(bounded_input);
    truncate_bounded_chars(&redacted, max_chars)
}

fn map_transcript_status(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = match trimmed.to_ascii_lowercase().as_str() {
        "done" | "completed" | "succeeded" => "completed",
        "running" | "in_progress" | "pending" => "running",
        "failed" | "error" => "failed",
        "cancelled" | "canceled" => "cancelled",
        other => return Some(other.to_owned()),
    };
    Some(normalized.to_owned())
}

fn normalize_stringified_json_str(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_owned())
    } else {
        raw.to_owned()
    }
}

/// Splits an identifier into lowercase ASCII words across `_`, `-`, `.`, other non-alphanumeric
/// separators, and camelCase / PascalCase / acronym boundaries (`apiKey`, `x-api-key`, `HTTPAuthToken`).
fn split_identifier_words(key: &str) -> Vec<String> {
    let chars: Vec<char> = key.trim().chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    for i in 0..chars.len() {
        let ch = chars[i];
        if !ch.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let split_before = if cur.is_empty() {
            false
        } else {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_ascii_lowercase());
            (ch.is_ascii_uppercase() && (prev.is_ascii_lowercase() || prev.is_ascii_digit()))
                || (ch.is_ascii_uppercase() && prev.is_ascii_uppercase() && next_is_lower)
        };
        if split_before && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(ch.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn is_sensitive_arg_key(key: &str) -> bool {
    let words = split_identifier_words(key);
    let Some(last) = words.last().map(String::as_str) else {
        return false;
    };
    let prev = words.len().checked_sub(2).map(|idx| words[idx].as_str());

    if matches!(
        last,
        "password"
            | "passwd"
            | "secret"
            | "secrets"
            | "token"
            | "authorization"
            | "cookie"
            | "cookies"
            | "credential"
            | "credentials"
            | "apikey"
            | "authtoken"
            | "accesstoken"
            | "clientsecret"
            | "privatekey"
            | "secretkey"
            | "setcookie"
    ) {
        return true;
    }

    if last == "tokens" {
        return !matches!(
            prev,
            Some(
                "max"
                    | "min"
                    | "input"
                    | "output"
                    | "prompt"
                    | "completion"
                    | "total"
                    | "cached"
                    | "cache"
                    | "used"
                    | "remaining"
                    | "context"
                    | "budget"
                    | "limit"
            )
        );
    }

    if matches!(last, "key" | "keys")
        && matches!(
            prev,
            Some(
                "api"
                    | "secret"
                    | "private"
                    | "signing"
                    | "encryption"
                    | "master"
                    | "access"
                    | "auth"
                    | "client"
                    | "session"
                    | "ssh"
                    | "pem"
                    | "rsa"
            )
        )
    {
        return true;
    }

    false
}

fn is_non_empty_json_value(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

/// Maximum byte length of a stringified nested JSON argument that we parse into structured JSON.
const MAX_NESTED_JSON_ARG_BYTES: usize = 64 * 1024;

fn sanitize_tool_arg_value(val: &Value, depth: usize) -> Value {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => val.clone(),
        Value::String(s) => {
            let normalized = normalize_stringified_json_str(s);
            let trimmed = normalized.trim();
            if depth < MAX_TOOL_ARG_DEPTH
                && trimmed.len() <= MAX_NESTED_JSON_ARG_BYTES
                && ((trimmed.starts_with('{') && trimmed.ends_with('}'))
                    || (trimmed.starts_with('[') && trimmed.ends_with(']')))
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
                && matches!(parsed, Value::Object(_) | Value::Array(_))
            {
                let next_depth = if depth == 0 { 0 } else { depth + 1 };
                return sanitize_tool_arg_value(&parsed, next_depth);
            }
            Value::String(redact_and_bound_text(
                &normalized,
                MAX_TOOL_ARG_STRING_CHARS,
            ))
        }
        Value::Array(arr) => {
            if depth >= MAX_TOOL_ARG_DEPTH {
                return Value::String("[truncated]".to_owned());
            }
            Value::Array(
                arr.iter()
                    .take(MAX_TOOL_ARG_CONTAINER_LEN)
                    .map(|item| sanitize_tool_arg_value(item, depth + 1))
                    .collect(),
            )
        }
        Value::Object(map) => {
            if depth >= MAX_TOOL_ARG_DEPTH {
                return Value::String("[truncated]".to_owned());
            }
            let mut out = serde_json::Map::new();
            for (k, v) in map.iter().take(MAX_TOOL_ARG_CONTAINER_LEN) {
                let clean_key = redact_and_bound_text(k, 128);
                let clean_val = if is_sensitive_arg_key(k) && is_non_empty_json_value(v) {
                    Value::String("[REDACTED]".to_owned())
                } else {
                    sanitize_tool_arg_value(v, depth + 1)
                };
                out.insert(clean_key, clean_val);
            }
            Value::Object(out)
        }
    }
}

fn sanitize_tool_args_root(val: &Value) -> Value {
    sanitize_tool_arg_value(val, 0)
}

/// Parses `<appData>/brain/<worker_conversation_id>/.system_generated/logs/transcript.jsonl`
/// deterministically into a paginated, redacted, bounded [`ObservedWorkerTranscriptPage`].
///
/// Silently skips torn trailing JSONL lines without crashing.
pub fn parse_agy_transcript_jsonl(
    child_session_id: &str,
    raw: &str,
    after_sequence: Option<u64>,
    before_sequence: Option<u64>,
    limit: usize,
    fallback_now_ms: u64,
) -> ObservedWorkerTranscriptPage {
    let mut by_seq: BTreeMap<u64, ChildTranscriptItem> = BTreeMap::new();
    let mut fallback_seq: u64 = 0;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            // Silently skip torn trailing or malformed JSONL line.
            continue;
        };
        fallback_seq = fallback_seq.saturating_add(1);
        let step_index = val.get("step_index").and_then(Value::as_u64);
        let sequence = step_index
            .map(|idx| idx.saturating_add(1))
            .unwrap_or(fallback_seq);

        let kind = opt_trimmed_str(&val, &["type", "kind"])
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "step".to_owned());
        let role = opt_trimmed_str(&val, &["source", "role"]).map(str::to_ascii_lowercase);
        let status = map_transcript_status(val.get("status").and_then(Value::as_str));

        let mut tool_names: Vec<String> = Vec::new();
        let mut tool_call_details: Vec<Value> = Vec::new();
        if let Some(arr) = val.get("tool_calls").and_then(Value::as_array) {
            for tc in arr {
                let Some(tc_name) = tc
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                tool_names.push(tc_name.to_owned());
                if tool_call_details.len() < MAX_TOOL_CALL_DETAILS {
                    let raw_args = tc
                        .get("args")
                        .or_else(|| tc.get("arguments"))
                        .unwrap_or(&Value::Null);
                    let sanitized_args = sanitize_tool_args_root(raw_args);
                    tool_call_details.push(json!({
                        "name": truncate_bounded_chars(tc_name, MAX_TRANSCRIPT_DETAIL_CHARS),
                        "args": sanitized_args,
                    }));
                }
            }
        }
        let name = if !tool_names.is_empty() {
            let preview: Vec<&str> = tool_names.iter().take(3).map(String::as_str).collect();
            let suffix = if tool_names.len() > 3 {
                format!(" (+{})", tool_names.len() - 3)
            } else {
                String::new()
            };
            Some(truncate_bounded_chars(
                &format!("{}{suffix}", preview.join(", ")),
                MAX_TRANSCRIPT_DETAIL_CHARS,
            ))
        } else {
            opt_trimmed_str(&val, &["name"])
                .map(|s| truncate_bounded_chars(s, MAX_TRANSCRIPT_DETAIL_CHARS))
        };

        let is_prose_step = matches!(
            kind.as_str(),
            "user_input" | "system_message" | "planner_response" | "agent_message" | "user_message"
        );
        let text_limit = if is_prose_step {
            MAX_TRANSCRIPT_PROSE_CHARS
        } else {
            MAX_TRANSCRIPT_TEXT_CHARS
        };
        // Extract visible prose ONLY (never mix `"thinking"` into `text`).
        let raw_text = opt_trimmed_str(&val, &["response", "content", "text"]);
        let text = raw_text.map(|t| redact_and_bound_text(t, text_limit));

        let thinking = opt_trimmed_str(&val, &["thinking"])
            .map(|t| redact_and_bound_text(t, MAX_TRANSCRIPT_THINKING_CHARS));

        let mut detail_parts: Vec<String> = Vec::new();
        if let Some(model) = opt_trimmed_str(&val, &["model"]) {
            detail_parts.push(model.to_owned());
        }
        if let Some(code) = val.get("exit_code").and_then(Value::as_i64) {
            detail_parts.push(format!("exit {code}"));
        }
        if !tool_names.is_empty() {
            detail_parts.push(format!("{} tool call(s)", tool_names.len()));
        }
        let detail = if detail_parts.is_empty() {
            None
        } else {
            Some(truncate_bounded_chars(
                &detail_parts.join(" · "),
                MAX_TRANSCRIPT_DETAIL_CHARS,
            ))
        };

        let mut payload_map = serde_json::Map::new();
        if let Some(model) = val.get("model").and_then(Value::as_str) {
            payload_map.insert("model".to_owned(), json!(model));
        }
        if let Some(code) = val.get("exit_code").and_then(Value::as_i64) {
            payload_map.insert("exit_code".to_owned(), json!(code));
        }
        if let Some(thinking_text) = thinking {
            payload_map.insert("thinking".to_owned(), json!(thinking_text));
        }
        if !tool_names.is_empty() {
            payload_map.insert(
                "tool_calls".to_owned(),
                json!(
                    tool_names
                        .iter()
                        .take(MAX_TOOL_CALL_DETAILS)
                        .collect::<Vec<_>>()
                ),
            );
            payload_map.insert(
                "tool_call_details".to_owned(),
                Value::Array(tool_call_details),
            );
        }
        let payload = if payload_map.is_empty() {
            Value::Null
        } else {
            Value::Object(payload_map)
        };

        let created_at = parse_json_timestamp_ms(val.get("created_at"), fallback_now_ms);
        let provider_item_id = Some(format!(
            "step-{}",
            step_index.unwrap_or_else(|| sequence.saturating_sub(1))
        ));

        by_seq.insert(
            sequence,
            ChildTranscriptItem {
                sequence,
                provider_item_id,
                kind,
                role,
                name,
                status,
                text,
                detail,
                payload,
                created_at,
            },
        );
    }

    let all: Vec<ChildTranscriptItem> = by_seq.into_values().collect();
    let capped = limit.clamp(1, 200);
    let (items, has_more) = if let Some(after) = after_sequence {
        let filtered: Vec<ChildTranscriptItem> =
            all.into_iter().filter(|i| i.sequence > after).collect();
        let has_more = filtered.len() > capped;
        (filtered.into_iter().take(capped).collect(), has_more)
    } else if let Some(before) = before_sequence {
        let filtered: Vec<ChildTranscriptItem> =
            all.into_iter().filter(|i| i.sequence < before).collect();
        let has_more = filtered.len() > capped;
        let start = filtered.len().saturating_sub(capped);
        (filtered[start..].to_vec(), has_more)
    } else {
        let has_more = all.len() > capped;
        let start = all.len().saturating_sub(capped);
        (all[start..].to_vec(), has_more)
    };

    ObservedWorkerTranscriptPage {
        child_session_id: child_session_id.to_owned(),
        items,
        has_more,
    }
}

/// Walks every path segment from `brain_root` down to `target` using `symlink_metadata`,
/// returning:
/// - `Ok(false)` if `brain_root` or any intermediate/target segment does not exist,
/// - `Err(...)` if `brain_root` or ANY segment is a symlink (preventing symlink escapes),
/// - `Ok(true)` if all segments exist and none are symlinks.
fn check_no_symlinks_under(brain_root: &Path, target: &Path) -> Result<bool> {
    let rel = target
        .strip_prefix(brain_root)
        .context("target path is outside agy brain root")?;
    let root_meta = match std::fs::symlink_metadata(brain_root) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to stat {}", brain_root.display()));
        }
    };
    if root_meta.file_type().is_symlink() {
        bail!(
            "refusing to follow symlink at agy brain root {}",
            brain_root.display()
        );
    }

    let mut cur = brain_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                let meta = match std::fs::symlink_metadata(&cur) {
                    Ok(m) => m,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("failed to stat {}", cur.display()));
                    }
                };
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing to follow symlink under agy brain directory: {}",
                        cur.display()
                    );
                }
            }
            _ => bail!("unsafe non-normal path component under agy brain directory"),
        }
    }
    Ok(true)
}

fn verify_contained_dir(brain_root: &Path, dir: &Path) -> Result<bool> {
    if !check_no_symlinks_under(brain_root, dir)? {
        return Ok(false);
    }
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("failed to stat {}", dir.display()))?;
    if !meta.file_type().is_dir() {
        return Ok(false);
    }
    let canon_root = std::fs::canonicalize(brain_root)
        .with_context(|| format!("failed to canonicalize {}", brain_root.display()))?;
    let canon_dir = std::fs::canonicalize(dir)
        .with_context(|| format!("failed to canonicalize {}", dir.display()))?;
    if !canon_dir.starts_with(&canon_root) {
        bail!(
            "directory {} escapes agy brain root {}",
            canon_dir.display(),
            canon_root.display()
        );
    }
    Ok(true)
}

fn open_contained_regular_file(brain_root: &Path, path: &Path) -> Result<Option<File>> {
    if !check_no_symlinks_under(brain_root, path)? {
        return Ok(None);
    }
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "refusing to read non-regular file under agy brain directory: {}",
            path.display()
        );
    }
    let canon_root = std::fs::canonicalize(brain_root)
        .with_context(|| format!("failed to canonicalize {}", brain_root.display()))?;
    let canon_path = std::fs::canonicalize(path)
        .with_context(|| format!("failed to canonicalize {}", path.display()))?;
    if !canon_path.starts_with(&canon_root) {
        bail!(
            "file {} escapes agy brain root {}",
            canon_path.display(),
            canon_root.display()
        );
    }
    let file = match File::open(&canon_path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to open {}", canon_path.display()));
        }
    };
    Ok(Some(file))
}

fn read_file_bounded_readonly(
    brain_root: &Path,
    path: &Path,
    max_bytes: u64,
) -> Result<Option<String>> {
    let Some(file) = open_contained_regular_file(brain_root, path)? else {
        return Ok(None);
    };
    let mut buf = Vec::new();
    let mut reader = BufReader::new(file).take(max_bytes);
    reader
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", path.display()))?;
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Reads at most the trailing `max_bytes` of a JSONL file strictly read-only.
///
/// When the file exceeds `max_bytes`, seeks to `len - max_bytes` and drops the initial partial
/// line (up to the first `\n`) so long-lived `board.jsonl` / `transcript.jsonl` files stay live
/// without unbounded memory growth.
fn read_jsonl_tail_bounded_readonly(
    brain_root: &Path,
    path: &Path,
    max_bytes: u64,
) -> Result<Option<String>> {
    let Some(mut file) = open_contained_regular_file(brain_root, path)? else {
        return Ok(None);
    };
    let file_len = file
        .metadata()
        .with_context(|| format!("failed to read metadata for {}", path.display()))?
        .len();
    let mut truncated_head = false;
    if file_len > max_bytes {
        file.seek(SeekFrom::Start(file_len - max_bytes))
            .with_context(|| format!("failed to seek {}", path.display()))?;
        truncated_head = true;
    }
    let mut buf = Vec::new();
    let mut reader = BufReader::new(file).take(max_bytes);
    reader
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated_head {
        if let Some(nl) = text.find('\n') {
            text.drain(..=nl);
        } else {
            text.clear();
        }
    }
    Ok(Some(text))
}

pub(crate) fn resolve_default_app_data_root() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("ANTIGRAVITY_CLI_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    Some(home.join(".gemini").join("antigravity-cli"))
}

/// Strictly read-only [`SwarmObservationSource`] for Antigravity (`agy`) swarms.
///
/// Inspects `<appData>/brain/<provider_session_id>/.system_generated/swarm/` and
/// `<appData>/brain/<worker_conversation_id>/.system_generated/logs/transcript.jsonl`
/// without ever writing to or modifying provider files.
#[derive(Clone, Debug)]
pub struct AgySwarmObservationSource {
    app_data_root: Option<PathBuf>,
}

impl Default for AgySwarmObservationSource {
    fn default() -> Self {
        Self::new()
    }
}

impl AgySwarmObservationSource {
    /// Creates an observation source using `ANTIGRAVITY_CLI_HOME` or `~/.gemini/antigravity-cli`.
    pub fn new() -> Self {
        Self {
            app_data_root: resolve_default_app_data_root(),
        }
    }

    /// Creates an observation source pinned to an explicit `<appData>` root directory.
    pub fn with_app_data_root(app_data_root: PathBuf) -> Self {
        Self {
            app_data_root: Some(app_data_root),
        }
    }

    /// Returns the configured `<appData>` root directory, if resolved.
    pub fn app_data_root(&self) -> Option<&Path> {
        self.app_data_root.as_deref()
    }

    fn brain_root(&self) -> Option<PathBuf> {
        self.app_data_root.as_deref().map(|r| r.join("brain"))
    }

    fn swarm_dir(&self, provider_session_id: &str) -> Result<Option<(PathBuf, PathBuf)>> {
        let safe_id = validate_safe_session_id(provider_session_id)?;
        let Some(brain_root) = self.brain_root() else {
            return Ok(None);
        };
        let dir = brain_root
            .join(safe_id)
            .join(".system_generated")
            .join("swarm");
        Ok(Some((brain_root, dir)))
    }

    fn worker_transcript_path(
        &self,
        worker_conversation_id: &str,
    ) -> Result<Option<(PathBuf, PathBuf)>> {
        let safe_id = validate_safe_session_id(worker_conversation_id)?;
        let Some(brain_root) = self.brain_root() else {
            return Ok(None);
        };
        let path = brain_root
            .join(safe_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        Ok(Some((brain_root, path)))
    }
}

/// Composes an [`ObservedSwarmSnapshot`] from raw `agy` swarm files (`swarm.json`,
/// `members.json`, `board.jsonl`, `plan.json`) purely in-memory with zero filesystem access.
pub fn parse_agy_swarm_snapshot_from_files(
    provider_session_id: &str,
    swarm_json: Option<&str>,
    members_json: Option<&str>,
    board_jsonl: Option<&str>,
    plan_json: Option<&str>,
    after_board_seq: u64,
    now_ms: u64,
) -> Result<Option<ObservedSwarmSnapshot>> {
    if swarm_json.is_none()
        && members_json.is_none()
        && board_jsonl.is_none()
        && plan_json.is_none()
    {
        return Ok(None);
    }

    let meta = swarm_json.and_then(|raw| parse_agy_swarm_meta(raw).ok());
    // Key `swarm_ref` canonically to `provider_session_id` (1:1 with the sidecar directory and
    // ACP wire `params.session_id`) so differing `swarm.json` aliases never cause split-brain
    // duplicate `SwarmGroup` / `SwarmAnchor` records.
    let swarm_ref = if !provider_session_id.trim().is_empty() {
        provider_session_id.trim().to_owned()
    } else {
        meta.as_ref()
            .map(|m| m.swarm_id.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("swarm")
            .to_owned()
    };

    let members_res = members_json
        .and_then(|raw| parse_agy_members(raw).ok())
        .unwrap_or_default();

    let member_status_map: BTreeMap<String, AgentRunStatus> = members_res
        .members
        .iter()
        .map(|m| (m.name.clone(), m.status))
        .collect();

    let plan_res = plan_json
        .and_then(|raw| parse_agy_plan_json(raw, Some(&member_status_map)).ok())
        .unwrap_or_default();

    let board_res = board_jsonl
        .map(|raw| parse_agy_board_jsonl(raw, after_board_seq, now_ms))
        .unwrap_or(AgyBoardParseResult {
            messages: Vec::new(),
            head_seq: after_board_seq,
            torn_lines_skipped: 0,
        });

    let title = members_res
        .title
        .or(plan_res.goal_title)
        .or(plan_res.goal_line)
        .map(|t| truncate_bounded_chars(&t, MAX_SWARM_TITLE_CHARS))
        .unwrap_or_default();

    Ok(Some(ObservedSwarmSnapshot {
        swarm_ref,
        title,
        status: members_res.inferred_status,
        members: members_res.members,
        board_messages: board_res.messages,
        plan_steps: plan_res.steps,
        board_head_seq: board_res.head_seq,
    }))
}

impl SwarmObservationSource for AgySwarmObservationSource {
    fn observe_swarm(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        after_board_seq: u64,
        now_ms: u64,
    ) -> Result<Option<ObservedSwarmSnapshot>> {
        if !is_agy_backend(backend_kind) {
            return Ok(None);
        }
        let Some((brain_root, dir)) = self.swarm_dir(provider_session_id)? else {
            return Ok(None);
        };
        if !verify_contained_dir(&brain_root, &dir)? {
            return Ok(None);
        }

        let swarm_json =
            read_file_bounded_readonly(&brain_root, &dir.join("swarm.json"), MAX_META_FILE_BYTES)?;
        let members_json = read_file_bounded_readonly(
            &brain_root,
            &dir.join("members.json"),
            MAX_META_FILE_BYTES,
        )?;
        let board_jsonl = read_jsonl_tail_bounded_readonly(
            &brain_root,
            &dir.join("board.jsonl"),
            MAX_JSONL_FILE_BYTES,
        )?;
        let plan_json =
            read_file_bounded_readonly(&brain_root, &dir.join("plan.json"), MAX_META_FILE_BYTES)?;

        let mut snapshot = parse_agy_swarm_snapshot_from_files(
            provider_session_id,
            swarm_json.as_deref(),
            members_json.as_deref(),
            board_jsonl.as_deref(),
            plan_json.as_deref(),
            after_board_seq,
            now_ms,
        )?;
        if let Some(ref mut snap) = snapshot
            && let Some(app_root) = self.app_data_root.as_deref()
            && let Ok(safe_id) = validate_safe_session_id(provider_session_id)
        {
            let worktrees_root = app_root.join("worktrees");
            let session_worktrees = worktrees_root.join(safe_id);
            if verify_contained_dir(&worktrees_root, &session_worktrees).unwrap_or(false)
                && let Ok(reader) = std::fs::read_dir(&session_worktrees)
            {
                let mut entries = BTreeSet::new();
                for entry in reader.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && entry.file_type().is_ok_and(|ft| ft.is_dir())
                    {
                        entries.insert(name.to_owned());
                    }
                }
                let exact_names: BTreeSet<String> = snap
                    .members
                    .iter()
                    .map(|m| format!("swarm-{}", m.name))
                    .collect();
                for member in &mut snap.members {
                    if member.workspace_path.is_some() {
                        continue;
                    }
                    let isolated = member.workspace_mode.as_deref().is_some_and(|m| {
                        m.eq_ignore_ascii_case("share") || m.eq_ignore_ascii_case("branch")
                    });
                    if !isolated {
                        continue;
                    }
                    let exact = format!("swarm-{}", member.name);
                    let prefix = format!("swarm-{}-", member.name);
                    let found = entries.get(&exact).or_else(|| {
                        entries.iter().find(|n| {
                            n.starts_with(&prefix)
                                && !exact_names.contains(*n)
                                && n.strip_prefix(&prefix).is_some_and(|suffix| {
                                    !suffix.is_empty()
                                        && suffix.chars().all(|c| c.is_ascii_hexdigit())
                                })
                        })
                    });
                    if let Some(dir_name) = found {
                        let candidate = session_worktrees.join(dir_name);
                        if verify_contained_dir(&worktrees_root, &candidate).unwrap_or(false)
                            && let Some(path_str) = candidate.to_str()
                        {
                            member.workspace_path = Some(path_str.to_owned());
                        }
                    }
                }
            }
        }
        Ok(snapshot)
    }

    fn read_worker_transcript(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        child_session_id: &str,
        after_sequence: Option<u64>,
        before_sequence: Option<u64>,
        limit: usize,
        now_ms: u64,
    ) -> Result<Option<ObservedWorkerTranscriptPage>> {
        if !is_agy_backend(backend_kind) {
            return Ok(None);
        }
        let _ = validate_safe_session_id(provider_session_id)?;
        let Some((brain_root, path)) = self.worker_transcript_path(child_session_id)? else {
            return Ok(None);
        };
        let Some(raw) = read_jsonl_tail_bounded_readonly(&brain_root, &path, MAX_JSONL_FILE_BYTES)?
        else {
            return Ok(None);
        };
        Ok(Some(parse_agy_transcript_jsonl(
            child_session_id,
            &raw,
            after_sequence,
            before_sequence,
            limit,
            now_ms,
        )))
    }
}
