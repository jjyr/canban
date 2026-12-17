//! Shared reversible Card lifecycle intents for detail, Board menus and Archive.
use crate::presenter::*;
use canban_types::Card;
use nsh_core::element::desktop::{MenuItem, popup_menu_at};
use nsh_core::prelude::*;
use serde_json::json;

#[derive(Clone, Copy)]
pub enum Action {
    Archive,
    Remove,
    Restore,
}

fn selected_card_thread_id(ui: Ui, card_id: &str) -> Option<String> {
    let tid = ui.chats.selected_thread.try_get()?;
    let matches = ui.snapshot.with_untracked(|s| {
        crate::chats::state::card_id_for_thread(s, &tid).as_deref() == Some(card_id)
    });
    matches.then_some(tid)
}

fn fallback_archived_card_thread(ui: Ui) {
    if ui.page.get_untracked() == "chats" {
        crate::chats::state::open_main(ui);
    } else if let Some(snap) = ui.snapshot.try_get() {
        let hosts = ui.hosts.get_untracked();
        let op_host = crate::chats::state::operating_host_id(&hosts, &snap);
        let main_tid = crate::chats::state::find_main_thread_id_for_host(&snap, &op_host);
        let _ = ui.chats.selected_thread.try_set(main_tid);
    }
}

/// Optimistically archive a Card by its (possibly host-prefixed) ID.
pub fn archive(ui: Ui, card_id: &str) {
    let Some(card) = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card_id).cloned())
    else {
        return;
    };
    apply(ui, card, Action::Archive);
}

pub fn apply(ui: Ui, card: Card, action: Action) {
    let card = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card.id).cloned())
        .unwrap_or(card);
    let id = card.id.clone();
    let now_ms = ui.now_ms();
    if !ui.has_rpc_dispatcher() {
        let prev_thread = matches!(action, Action::Archive | Action::Remove)
            .then(|| selected_card_thread_id(ui, &id))
            .flatten();
        ui.snapshot.update(|s| {
            if let Some(c) = s.cards.iter_mut().find(|c| c.id == id) {
                match action {
                    Action::Archive => c.archived_at = Some(now_ms),
                    Action::Remove => c.removed_at = Some(now_ms),
                    Action::Restore => {
                        c.archived_at = None;
                        c.removed_at = None;
                    }
                }
                c.revision += 1;
            }
        });
        if prev_thread.is_some() {
            fallback_archived_card_thread(ui);
        }
        if matches!(action, Action::Remove) {
            ui.card.set(String::new());
            ui.page.set("board".into());
        }
        return;
    }
    let method = match action {
        Action::Archive => "card.archive",
        Action::Remove => "card.remove",
        Action::Restore => "card.restore",
    };
    if ui.is_entity_pending_untracked(&id) || ui.is_method_pending(method) {
        return;
    }
    let kind = match action {
        Action::Archive => InFlightMutationKind::CardArchive {
            archived_at: now_ms,
        },
        Action::Remove => InFlightMutationKind::CardRemove { removed_at: now_ms },
        Action::Restore => InFlightMutationKind::CardRestore,
    };
    let prev_card = ui.card.get_untracked();
    let prev_page = ui.page.get_untracked();
    let prev_standalone = ui.card_standalone.get_untracked();
    let prev_thread = matches!(action, Action::Archive | Action::Remove)
        .then(|| selected_card_thread_id(ui, &id))
        .flatten();
    let closed_view = prev_card == id && matches!(action, Action::Remove);
    let op_id = ui.begin_in_flight(id.clone(), kind);
    if prev_thread.is_some() {
        fallback_archived_card_thread(ui);
    }
    if closed_view {
        ui.card.set(String::new());
        ui.page.set("board".into());
    }
    let verb = match action {
        Action::Archive => "archive",
        Action::Remove => "remove",
        Action::Restore => "restore",
    };
    dispatch_complete(
        ui,
        method,
        json!({"card_id":id,"revision":card.revision}),
        move |res| match res {
            Ok(_) => ui.finish_in_flight(op_id, true, None),
            Err(err) => {
                ui.finish_in_flight(op_id, false, Some(format!("Failed to {verb} Card: {err}")));
                if let Some(tid) = prev_thread {
                    if ui.page.get_untracked() == "chats" {
                        crate::chats::state::open_thread(ui, tid);
                    } else {
                        let _ = ui.chats.selected_thread.try_set(tid);
                    }
                }
                if closed_view && ui.card.get_untracked().is_empty() {
                    ui.card_standalone.set(prev_standalone);
                    ui.card.set(prev_card);
                    ui.page.set(prev_page);
                }
            }
        },
    );
}
pub fn items(ui: Ui, card: Card) -> Vec<MenuItem> {
    let inactive = card.archived_at.is_some() || card.removed_at.is_some();
    let entity_busy = ui.is_entity_pending_untracked(&card.id);
    let saved = card.clone();
    let mut items = vec![
        MenuItem::new(if inactive {
            "Restore Card"
        } else {
            "Archive Card"
        })
        .disabled(entity_busy)
        .on_select(move || {
            apply(
                ui,
                saved.clone(),
                if inactive {
                    Action::Restore
                } else {
                    Action::Archive
                },
            )
        }),
    ];
    let terminal_card = card.id.clone();
    let has_live_terminal = !crate::terminals::card_live_entries_for_ui(ui, &card.id).is_empty();
    let mut insert_at = 0;
    items.insert(
        insert_at,
        MenuItem::new(if has_live_terminal {
            "Open Card Terminal".to_owned()
        } else if let Some(aid) = card.assignee.as_deref() {
            format!("Open @{aid} Session")
        } else {
            "Open Card Terminal".to_owned()
        })
        .disabled(
            (inactive && !has_live_terminal)
                || ui.is_method_pending("terminal.create")
                || ui.is_method_pending("agent.open"),
        )
        .on_select(move || crate::terminals::open_card_quick(ui, &terminal_card)),
    );
    insert_at += 1;
    if !inactive {
        let mut assign_items: Vec<MenuItem> = ui
            .runtimes
            .get_untracked()
            .into_iter()
            .filter(|p| p.enabled)
            .map(|p| {
                let cid = card.id.clone();
                let pid = p.id.clone();
                let label_id = pid.clone();
                let checked = card.assignee.as_deref() == Some(pid.as_str());
                MenuItem::new(format!("@{label_id}"))
                    .checked(checked)
                    .disabled(entity_busy || ui.is_method_pending("card.update"))
                    .on_select(move || crate::presenter::assign_card(ui, &cid, Some(&pid)))
            })
            .collect();
        if card.assignee.is_some() {
            let cid = card.id.clone();
            if !assign_items.is_empty() {
                assign_items.push(MenuItem::separator());
            }
            assign_items.push(
                MenuItem::new("Unassign")
                    .disabled(entity_busy || ui.is_method_pending("card.update"))
                    .on_select(move || crate::presenter::assign_card(ui, &cid, None)),
            );
        }
        if !assign_items.is_empty() {
            items.insert(insert_at, MenuItem::submenu("Assign Agent", assign_items));
            insert_at += 1;
        }
    }
    if !inactive && !card.resolved() {
        let resolve_card = card.clone();
        items.insert(
            insert_at,
            MenuItem::new("Mark as Resolved")
                .disabled(crate::card::resolve_busy(ui) || entity_busy)
                .on_select(move || crate::card::resolve_start(ui, resolve_card.clone())),
        );
        insert_at += 1;
    } else if !inactive && card.resolved() && !card.merged() {
        let reopen_card = card.clone();
        items.insert(
            insert_at,
            MenuItem::new("Reopen Card")
                .disabled(crate::card::resolve_busy(ui) || entity_busy)
                .on_select(move || crate::card::resolve_reopen(ui, reopen_card.clone())),
        );
        insert_at += 1;
    }
    if !inactive
        && !card.resolved()
        && (crate::review::card_has_pr(&card) || card.worktree.is_some() || card.branch.is_some())
    {
        let default_prof = crate::sessions::default_review_profile(ui);
        let review_cid = card.id.clone();
        items.insert(
            insert_at,
            MenuItem::new(format!("Agent Review PR (@{default_prof})"))
                .disabled(entity_busy || ui.is_method_pending("review.run_agent"))
                .on_select(move || crate::review::start_agent_review(ui, &review_cid, None, None)),
        );
    }
    // GitHub removal excludes a source from intake; local Cards only archive.
    if card.removed_at.is_none() && card.github_issue().is_some() {
        items.push(
            MenuItem::new("Remove from Board")
                .disabled(entity_busy)
                .on_select(move || apply(ui, card.clone(), Action::Remove)),
        );
    }
    items
}
pub fn menu(ui: Ui, card: Card, position: Point<Points>) {
    ui.spawn(async move {
        popup_menu_at(items(ui, card), position).await;
    });
}
