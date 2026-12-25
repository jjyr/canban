//! Shared, wasm-safe formatting helpers for Canban MCP & ACP tool names and approval cards.

use serde_json::{Map, Value};

/// Strip leading `mcp__<server>__` and/or `canban_` prefixes (case-insensitive) and return
/// `(bare_lowercase_name, had_prefix)`.
fn canonical_tool_name(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let lower = trimmed.to_ascii_lowercase();
    let mut rest = lower.as_str();
    let mut had_prefix = false;

    if let Some(after_mcp) = rest.strip_prefix("mcp__")
        && let Some(idx) = after_mcp.find("__")
        && idx > 0
        && idx + 2 < after_mcp.len()
    {
        rest = &after_mcp[idx + 2..];
        had_prefix = true;
    }

    if let Some(after_canban) = rest.strip_prefix("canban_")
        && !after_canban.is_empty()
    {
        rest = after_canban;
        had_prefix = true;
    }

    (rest.to_owned(), had_prefix)
}

fn builtin_tool_label(bare: &str) -> Option<&'static str> {
    match bare {
        "list_projects" => Some("List projects"),
        "list_tasks" | "list_cards" => Some("List tasks"),
        "get_task" | "get_card" => Some("Get task"),
        "create_task" | "dispatch_card" => Some("Create task"),
        "update_task" | "update_card" => Some("Update task"),
        "deliver_card" => Some("Deliver task"),
        "get_diff" => Some("Inspect diff"),
        "post_message" => Some("Post message"),
        "ask_user" => Some("Ask user"),
        "list_needs_you" => Some("List pending actions"),
        "retry_schedule" => Some("Retry schedule"),
        "bot_schedule_list" => Some("List schedules"),
        "bot_schedule_create" => Some("Create schedule"),
        "bot_schedule_update" => Some("Update schedule"),
        "bot_schedule_delete" => Some("Delete schedule"),
        "trigger_workflow" => Some("Trigger workflow"),
        "approve_gate" => Some("Approve gate"),
        "rework_gate" => Some("Request rework"),
        "workflow_check" => Some("Validate workflow"),
        "workflow_apply" => Some("Apply workflow"),
        "report_outcome" => Some("Report outcome"),
        "batch_report" => Some("Report merge batch"),
        "worktree_list" => Some("List worktrees"),
        "worktree_create" => Some("Create worktree"),
        "worktree_status" => Some("Check worktree status"),
        "worktree_remove" => Some("Remove worktree"),
        "pr_create" => Some("Create pull request"),
        "resolve_permission" => Some("Resolve approval"),
        "list_hosts" => Some("List hosts"),
        "remote_call" => Some("Remote host call"),
        _ => None,
    }
}

fn is_canban_or_mcp_tool(raw: &str) -> bool {
    let (bare, had_prefix) = canonical_tool_name(raw);
    had_prefix || builtin_tool_label(&bare).is_some()
}

fn snake_to_sentence_case(raw: &str) -> String {
    let words: Vec<&str> = raw
        .split(['_', '-'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return raw.trim().to_owned();
    }
    let mut out = String::new();
    for (idx, word) in words.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let lower = word.to_ascii_lowercase();
        if idx == 0 {
            let mut chars = lower.chars();
            if let Some(first) = chars.next() {
                for ch in first.to_uppercase() {
                    out.push(ch);
                }
                out.push_str(chars.as_str());
            }
        } else {
            out.push_str(&lower);
        }
    }
    out
}

/// Format a raw MCP or ACP tool name into a clean, human-readable English display label.
pub fn format_tool_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let (bare, had_prefix) = canonical_tool_name(trimmed);
    if let Some(label) = builtin_tool_label(&bare) {
        return label.to_owned();
    }
    if had_prefix {
        return snake_to_sentence_case(&bare);
    }

    // Clean up raw snake_case ACP tool identifiers (e.g. `run_command` -> `Run command`),
    // while preserving already-readable titles (e.g. `"Run git push..."`, `"bash"`, `"shell"`).
    if trimmed.contains('_')
        && !trimmed.chars().any(char::is_whitespace)
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return snake_to_sentence_case(trimmed);
    }

    trimmed.to_owned()
}

/// Strip redundant action-card title prefixes (`Permission required:`, `Proposal:`) and format
/// any raw Canban/MCP tool name into its human-readable English label.
pub fn clean_action_card_title(raw: &str) -> String {
    let trimmed = raw.trim();
    for prefix in ["Permission required:", "Proposal:"] {
        if let Some(rest) = trimmed
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .map(|_| trimmed[prefix.len()..].trim())
            .filter(|rest| !rest.is_empty())
        {
            return format_tool_display_name(rest);
        }
    }
    format_tool_display_name(trimmed)
}

/// Returns `true` when an approval card body is a legacy internal policy reason string that
/// should not be surfaced verbatim to users.
pub fn is_internal_policy_reason(body: &str) -> bool {
    let lower = body.trim().to_ascii_lowercase();
    lower.starts_with("policy requires approval for")
        || lower.starts_with("untrusted external source cannot auto-approve")
}

/// Whether a structured approval field value is best rendered in a monospace font.
pub fn field_uses_mono(label: &str) -> bool {
    matches!(
        label,
        "Branch"
            | "Base"
            | "File"
            | "Path"
            | "Cron"
            | "Schedule"
            | "Task"
            | "Project"
            | "Thread"
            | "Host"
            | "Method"
    )
}

fn normalize_single_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_clean(raw: &str, max_chars: usize) -> String {
    let normalized = normalize_single_line(raw);
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let head: String = normalized
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    format!("{}…", head.trim_end())
}

fn pick_str(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        obj.get(*k)
            .and_then(Value::as_str)
            .map(normalize_single_line)
            .filter(|s| !s.is_empty())
    })
}

fn parse_args_object(val: &Value) -> Option<Map<String, Value>> {
    if let Some(obj) = val.as_object() {
        return Some(obj.clone());
    }
    if let Some(s) = val.as_str().map(str::trim)
        && s.starts_with('{')
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(s)
    {
        return Some(obj);
    }
    None
}

fn extract_tool_and_args(payload: &Value) -> Option<(String, Map<String, Value>, bool)> {
    // 1. `mcp_approval` payload: `{ "tool": "...", "arguments": { ... } }`
    if let Some(tool) = payload
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let args = ["arguments", "input"]
            .iter()
            .find_map(|key| payload.get(*key).and_then(parse_args_object))
            .unwrap_or_default();
        return Some((tool.to_owned(), args, true));
    }

    // 2. ACP `permission` payload: `{ "tool_call": { "name"|"title": "...", "rawInput"|"input"|"arguments": { ... } } }`
    if let Some(tc) = payload.get("tool_call").and_then(Value::as_object) {
        let tool = ["name", "title"]
            .iter()
            .find_map(|key| {
                tc.get(*key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        let is_canban = is_canban_or_mcp_tool(tool);
        if !is_canban {
            return None;
        }
        let args = ["rawInput", "input", "arguments"]
            .iter()
            .find_map(|key| tc.get(*key).and_then(parse_args_object))
            .unwrap_or_default();
        return Some((tool.to_owned(), args, false));
    }

    None
}

/// Extract up to 4 structured `(label, value)` rows from an `mcp_approval` or Canban ACP
/// `permission` payload for aligned display on approval cards.
pub fn extract_approval_fields(payload: &Value) -> Vec<(String, String)> {
    let Some((raw_tool, args, _is_mcp_approval)) = extract_tool_and_args(payload) else {
        return Vec::new();
    };
    if args.is_empty() {
        return Vec::new();
    }

    let (bare, _) = canonical_tool_name(&raw_tool);
    let mut fields: Vec<(String, String)> = Vec::new();

    match bare.as_str() {
        "pr_create" => {
            if let Some(title) = pick_str(&args, &["title"]) {
                fields.push(("Title".into(), truncate_clean(&title, 120)));
            }
            if let Some(branch) = pick_str(&args, &["branch", "head"]) {
                let value = match pick_str(&args, &["base_branch", "base"]) {
                    Some(base) => format!("{branch} -> {base}"),
                    None => branch,
                };
                fields.push(("Branch".into(), truncate_clean(&value, 120)));
            }
        }
        "workflow_apply" | "workflow_check" => {
            if let Some(file) = pick_str(&args, &["filename", "file", "path"]) {
                fields.push(("File".into(), truncate_clean(&file, 120)));
            }
            if let Some(project) = pick_str(&args, &["project_id"]) {
                fields.push(("Project".into(), truncate_clean(&project, 80)));
            }
        }
        "bot_schedule_create" | "bot_schedule_update" | "bot_schedule_delete" => {
            if let Some(name) = pick_str(&args, &["name"]) {
                fields.push(("Name".into(), truncate_clean(&name, 100)));
            }
            if let Some(cron) = pick_str(&args, &["cron", "schedule"]) {
                fields.push(("Cron".into(), truncate_clean(&cron, 80)));
            }
            if let Some(prompt) = pick_str(&args, &["prompt"]) {
                fields.push(("Prompt".into(), truncate_clean(&prompt, 96)));
            }
            if let Some(id) = pick_str(&args, &["id", "schedule_id"]) {
                fields.push(("Schedule".into(), truncate_clean(&id, 80)));
            }
        }
        "worktree_create" | "worktree_remove" => {
            let branch = pick_str(&args, &["branch"]);
            if let Some(ref b) = branch {
                fields.push(("Branch".into(), truncate_clean(b, 120)));
            }
            if let Some(base) = pick_str(&args, &["base_branch", "base"]) {
                fields.push(("Base".into(), truncate_clean(&base, 100)));
            }
            if args.get("force").and_then(Value::as_bool) == Some(true) {
                fields.push(("Force".into(), "true".into()));
            }
            if branch.is_none()
                && let Some(path) = pick_str(&args, &["path", "worktree_path"])
            {
                fields.push(("Path".into(), truncate_clean(&path, 120)));
            }
        }
        "create_task" | "update_task" | "dispatch_card" | "update_card" | "deliver_card" => {
            if let Some(title) = pick_str(&args, &["title"]) {
                fields.push(("Title".into(), truncate_clean(&title, 120)));
            }
            if let Some(stage) = pick_str(&args, &["stage", "column"]) {
                fields.push(("Stage".into(), truncate_clean(&stage, 60)));
            }
            if let Some(task) = pick_str(&args, &["task_id", "card_id"]) {
                fields.push(("Task".into(), truncate_clean(&task, 80)));
            }
            if let Some(project) = pick_str(&args, &["project_id"]) {
                fields.push(("Project".into(), truncate_clean(&project, 80)));
            }
        }
        "approve_gate" | "rework_gate" => {
            if let Some(task) = pick_str(&args, &["task_id", "card_id"]) {
                fields.push(("Task".into(), truncate_clean(&task, 80)));
            }
            if let Some(feedback) = pick_str(&args, &["feedback", "comment", "reason"]) {
                fields.push(("Feedback".into(), truncate_clean(&feedback, 120)));
            }
        }
        "post_message" => {
            if let Some(text) = pick_str(&args, &["text", "message", "body"]) {
                fields.push(("Text".into(), truncate_clean(&text, 120)));
            }
            if let Some(thread) = pick_str(&args, &["thread_id"]) {
                fields.push(("Thread".into(), truncate_clean(&thread, 80)));
            }
        }
        "remote_call" => {
            if let Some(host) = pick_str(&args, &["host_id", "host"]) {
                fields.push(("Host".into(), truncate_clean(&host, 80)));
            }
            if let Some(method) = pick_str(&args, &["method"]) {
                fields.push(("Method".into(), truncate_clean(&method, 80)));
            }
        }
        _ => {}
    }

    if fields.is_empty() {
        for (label, key) in [
            ("Title", "title"),
            ("Name", "name"),
            ("Branch", "branch"),
            ("File", "filename"),
            ("Path", "path"),
            ("Method", "method"),
            ("Stage", "stage"),
        ] {
            if let Some(val) = pick_str(&args, &[key]) {
                fields.push((label.into(), truncate_clean(&val, 120)));
                if fields.len() >= 4 {
                    break;
                }
            }
        }
    }

    fields.truncate(4);
    fields
}

/// Extract a concise single-phrase target hint for collapsed resolved approval cards
/// (e.g. `Fix session reconnect race`, `feat/old-experiment`, `default.yaml`, `Daily triage`).
pub fn extract_approval_target_hint(payload: &Value) -> Option<String> {
    let (raw_tool, args, _) = extract_tool_and_args(payload)?;
    if args.is_empty() {
        return None;
    }

    let (bare, _) = canonical_tool_name(&raw_tool);
    let candidate = match bare.as_str() {
        "pr_create" => pick_str(&args, &["title", "branch", "head"]),
        "workflow_apply" | "workflow_check" => pick_str(&args, &["filename", "file", "path"]),
        "bot_schedule_create" | "bot_schedule_update" | "bot_schedule_delete" => {
            pick_str(&args, &["name", "id", "schedule_id"])
        }
        "worktree_create" | "worktree_remove" => pick_str(&args, &["branch", "path"]),
        "create_task" | "update_task" | "dispatch_card" | "update_card" | "deliver_card" => {
            pick_str(&args, &["title", "task_id", "card_id"])
        }
        "approve_gate" | "rework_gate" => pick_str(&args, &["task_id", "card_id"]),
        "post_message" => pick_str(&args, &["text", "message", "thread_id"]),
        "remote_call" => pick_str(&args, &["method", "host_id", "host"]),
        _ => pick_str(
            &args,
            &[
                "title", "name", "branch", "filename", "path", "method", "stage",
            ],
        ),
    };

    candidate.map(|s| truncate_clean(&s, 48))
}
