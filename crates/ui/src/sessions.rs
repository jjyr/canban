//! Shared default Agent profile lookup helpers.
use crate::presenter::*;

pub fn default_review_profile(ui: Ui) -> String {
    ui.runtimes
        .with(|profiles| {
            profiles
                .iter()
                .find(|p| p.id == "reviewer" && p.enabled)
                .map(|p| p.id.clone())
        })
        .unwrap_or_else(|| default_profile(ui))
}

/// The configured default Agent, falling back to `developer` and then the first
/// enabled profile. Shared by standalone worktree launches and review submission.
pub fn default_profile(ui: Ui) -> String {
    let def = ui.default_agent.get_untracked();
    ui.runtimes
        .with_untracked(|profiles| {
            profiles
                .iter()
                .find(|p| p.id == def)
                .or_else(|| profiles.iter().find(|p| p.id == "developer"))
                .or_else(|| profiles.first())
                .map(|p| p.id.clone())
        })
        .unwrap_or_else(|| {
            if def.is_empty() {
                "developer".into()
            } else {
                def
            }
        })
}
