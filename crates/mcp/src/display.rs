//! Human-readable display helpers for MCP tool names.

fn strip_mcp_server_prefix(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix("mcp__")
        && let Some((_, tail)) = rest.split_once("__")
    {
        return tail;
    }
    raw
}

/// Converts a raw MCP tool name (e.g. `canban_bot_schedule_create` or
/// `mcp__canban__canban_create_task`) into a concise, English human-readable label.
pub fn humanize_mcp_tool_name(raw_name: &str) -> String {
    let trimmed = raw_name.trim();
    let base = strip_mcp_server_prefix(trimmed);

    if let Some(label) = match base {
        "canban_list_projects" => Some("List projects"),
        "canban_list_tasks" | "canban_list_cards" => Some("List tasks"),
        "canban_get_task" | "canban_get_card" => Some("Get task"),
        "canban_create_task" | "canban_dispatch_card" => Some("Create task"),
        "canban_update_task" | "canban_update_card" => Some("Update task"),
        "canban_resolve_task" | "canban_resolve_card" => Some("Resolve task"),
        "canban_reopen_task" | "canban_reopen_card" => Some("Reopen task"),
        "canban_archive_task" | "canban_archive_card" => Some("Archive task"),
        "canban_get_diff" => Some("Inspect diff"),
        "canban_post_message" => Some("Post message"),
        "canban_ask_user" => Some("Ask user"),
        "canban_list_needs_you" => Some("List pending actions"),
        "canban_retry_schedule" => Some("Retry schedule"),
        "canban_bot_schedule_list" => Some("List schedules"),
        "canban_bot_schedule_create" => Some("Create schedule"),
        "canban_bot_schedule_update" => Some("Update schedule"),
        "canban_bot_schedule_delete" => Some("Delete schedule"),
        "canban_autopilot_checkpoint" => Some("Report autopilot checkpoint"),
        "canban_autopilot_control" => Some("Control autopilot"),
        "canban_autopilot_status" => Some("Check autopilot status"),
        "canban_trigger_workflow" => Some("Trigger workflow"),
        "canban_approve_gate" => Some("Approve gate"),
        "canban_rework_gate" => Some("Request rework"),
        "canban_workflow_check" => Some("Validate workflow"),
        "canban_workflow_apply" => Some("Apply workflow"),
        "canban_report_outcome" => Some("Report outcome"),
        "canban_batch_report" => Some("Report merge batch"),
        "canban_worktree_list" => Some("List worktrees"),
        "canban_worktree_create" => Some("Create worktree"),
        "canban_worktree_status" => Some("Check worktree status"),
        "canban_worktree_remove" => Some("Remove worktree"),
        "canban_pr_create" => Some("Create pull request"),
        "canban_resolve_permission" => Some("Resolve approval"),
        "canban_list_hosts" => Some("List hosts"),
        "canban_remote_call" => Some("Remote host call"),
        _ => None,
    } {
        return label.to_owned();
    }

    let stripped = base.strip_prefix("canban_").unwrap_or(base);
    let words: Vec<&str> = stripped
        .split(['_', '-', ' '])
        .filter(|part| !part.is_empty())
        .collect();
    if words.is_empty() {
        return trimmed.to_owned();
    }

    let joined = words.join(" ").to_lowercase();
    let mut chars = joined.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::with_capacity(joined.len());
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
            out
        }
        None => trimmed.to_owned(),
    }
}
