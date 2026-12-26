//! Shared default Agent runtime and actor display helpers.
use crate::presenter::*;
use canban_types::{Bot, is_legacy_role_id};

/// Resolves the host's default ACP runtime for reviews (never returning legacy role identities).
pub fn default_review_runtime(ui: Ui) -> String {
    default_profile(ui)
}

/// The host's configured default ACP runtime, falling back to the first enabled
/// non-identity runtime. Returns an empty string when none is configured.
pub fn default_profile(ui: Ui) -> String {
    if let Some(agent) = ui
        .snapshot
        .with_untracked(|s| s.default_acp_agent.clone())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !is_legacy_role_id(s))
    {
        return agent;
    }
    let hosts = ui.hosts.get_untracked();
    let op_host = ui
        .snapshot
        .with_untracked(|s| crate::chats::state::operating_host_id(&hosts, s));
    let acp_default = crate::chats::state::acp_runtimes_for_host_untracked(ui, &op_host)
        .default_acp_agent
        .trim()
        .to_owned();
    if !acp_default.is_empty() && !is_legacy_role_id(&acp_default) {
        return acp_default;
    }
    if let Some(rt) = ui.runtimes.with_untracked(|profiles| {
        profiles
            .iter()
            .find(|p| p.enabled && !p.is_identity())
            .or_else(|| profiles.iter().find(|p| !p.is_identity()))
            .map(|p| p.id.clone())
    }) {
        return rt;
    }
    let def = ui.scheduler_prefs.default_agent.get_untracked();
    let trimmed = def.trim();
    if !trimmed.is_empty() && !is_legacy_role_id(trimmed) {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

/// Clean display label for a runtime identifier (no `@` prefix).
/// Empty or legacy role IDs (`developer`, `reviewer`, `planner`, `merger`) map to `"Task Agent"`.
pub fn runtime_display_label(id: &str) -> String {
    let clean = id.trim().trim_start_matches('@');
    if clean.is_empty() || is_legacy_role_id(clean) {
        "Task Agent".to_owned()
    } else {
        canban_runtimes::display_name(clean)
            .map(str::to_owned)
            .unwrap_or_else(|| clean.to_owned())
    }
}

/// Resolves a Bot display name if `id` matches a Bot (`id` or `slug`);
/// otherwise returns a clean runtime display label (no `@` prefix) or `"Task Agent"`.
pub fn bot_or_runtime_label(bots: &[Bot], id: &str) -> String {
    let clean = id.trim().trim_start_matches('@');
    if !clean.is_empty()
        && let Some(bot) = bots.iter().find(|b| b.id == clean || b.slug == clean)
    {
        return bot.name.clone();
    }
    runtime_display_label(clean)
}
