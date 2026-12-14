//! Shared default Agent profile lookup and Card session helpers.
use crate::presenter::*;
use serde_json::{Value, json};

/// If `agent.open` routed to a Bot Chat thread, navigate to that thread and return `true`.
pub(crate) fn handle_routed_to_bot(ui: Ui, reply: &Value) -> bool {
    if reply["routed_to_bot"] == true
        && let Some(thread_id) = reply["thread_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        ui.card_terminal_open.set(false);
        ui.card_terminal_focused.set(false);
        crate::chats::state::open_thread(ui, thread_id.to_owned());
        return true;
    }
    false
}

/// Explicit Start/Resume intent for a specific Card/profile conversation.
pub fn open(ui: Ui, card: String, profile: String) {
    if ui.is_method_pending("agent.open") {
        return;
    }
    let key = canban_types::Conversation::key(&card, &profile);
    if let Some(row) = ui
        .snapshot
        .with_untracked(crate::terminals::model::conversations)
        .into_iter()
        .find(|r| r.id == key)
    {
        if crate::terminals::model::closed(&row) {
            crate::terminals::navigation::resume(ui, &key);
        } else {
            ui.open_card_with_terminal(card, Some(key));
        }
        return;
    }
    let origin = ui.location();
    let conversation = canban_types::Conversation::key(&card, &profile);
    let card_for_open = card.clone();
    let mut params = json!({"card_id":card,"profile_id":profile});
    crate::terminals::attach_launch_size(&mut params, ui, true);
    dispatch_then(ui, "agent.open", params, move |v| {
        if ui.location() != origin {
            return;
        }
        if handle_routed_to_bot(ui, &v) {
            return;
        }
        if v["terminal_id"].as_str().is_some() {
            ui.open_card_with_terminal(card_for_open, Some(conversation));
        }
    });
}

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
