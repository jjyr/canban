//! Active viewer presence lease synchronization (`viewer.presence`).
//! Protects viewed Cards and managed Terminals from auto-reclaim without SQLite writes.

use crate::presenter::Ui;
#[cfg(target_arch = "wasm32")]
use crate::presenter::blocking;
use canban_types::Snapshot;
use nsh_core::{platform::Lifecycle, prelude::*};
use serde_json::json;
use std::{
    sync::{Mutex, OnceLock},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresenceTarget {
    pub host_id: String,
    pub card_id: Option<String>,
    pub terminal_id: Option<String>,
}

fn client_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(canban_types::uuid_v4).as_str()
}

fn active_target_slot() -> &'static Mutex<[Option<PresenceTarget>; 2]> {
    static TARGET: OnceLock<Mutex<[Option<PresenceTarget>; 2]>> = OnceLock::new();
    TARGET.get_or_init(Default::default)
}

fn last_sent_slot() -> &'static Mutex<[Option<PresenceTarget>; 2]> {
    static SENT: OnceLock<Mutex<[Option<PresenceTarget>; 2]>> = OnceLock::new();
    SENT.get_or_init(Default::default)
}

fn publish_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(Default::default)
}

fn preferred_terminal_size_slot() -> &'static Mutex<Option<(u16, u16)>> {
    static SIZE: OnceLock<Mutex<Option<(u16, u16)>>> = OnceLock::new();
    SIZE.get_or_init(Default::default)
}

/// Resolves which Card and/or Terminal the active window is currently viewing.
/// Returns `None` when the window is inactive/blurred or on non-Card/non-Terminal pages.
#[allow(clippy::too_many_arguments)]
pub fn resolve_presence(
    snapshot: &Snapshot,
    page: &str,
    card: &str,
    card_terminal_open: bool,
    card_tab: &str,
    terminal_selection: &str,
    narrow: bool,
    terminal_sidebar: bool,
    active_window: bool,
) -> Option<PresenceTarget> {
    if !active_window {
        return None;
    }
    match page {
        "card" => {
            let cid = card.trim();
            if cid.is_empty() {
                return None;
            }
            let tid = card_tab.trim();
            Some(PresenceTarget {
                host_id: snapshot.card_host(cid).to_owned(),
                card_id: Some(cid.to_owned()),
                terminal_id: (card_terminal_open && !tid.is_empty()).then(|| tid.to_owned()),
            })
        }
        "terminals" | "terminal" => {
            if narrow && terminal_sidebar {
                return None;
            }
            let tid = terminal_selection.trim();
            if tid.is_empty() {
                return None;
            }
            Some(PresenceTarget {
                host_id: snapshot.terminal_host(tid).to_owned(),
                card_id: None,
                terminal_id: Some(tid.to_owned()),
            })
        }
        _ => None,
    }
}

fn send_presence(pane: usize, host_id: &str, card_id: Option<&str>, terminal_id: Option<&str>) {
    if !crate::backend::is_connected() {
        return;
    }
    let mut payload = json!({
        "client_id": format!("{}:{pane}", client_id()),
        "host_id": host_id,
        "card_id": card_id,
        "terminal_id": terminal_id,
    });
    if card_id.is_some() || terminal_id.is_some() {
        let size = preferred_terminal_size_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "native-client")]
        let size = size.or_else(canban_terminal::last_viewport_size);
        #[cfg(not(feature = "native-client"))]
        let size = *size;
        if let Some((cols, rows)) = size {
            payload["terminal_size"] = json!({ "cols": cols, "rows": rows });
        }
    }
    let _ = crate::routed_call("viewer.presence", payload, None);
}

fn flush_presence_sync(heartbeat: bool) {
    if !crate::backend::is_connected() {
        return;
    }
    let _guard = publish_lock().lock().unwrap_or_else(|e| e.into_inner());
    let desired = active_target_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let prev = last_sent_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if !heartbeat && prev == desired {
        return;
    }
    for (pane, (old, next)) in prev.iter().zip(&desired).enumerate() {
        if let Some(old) = old
            && next
                .as_ref()
                .is_none_or(|target| target.host_id != old.host_id)
        {
            send_presence(pane, &old.host_id, None, None);
        }
        if let Some(next) = next
            && (heartbeat || Some(next) != old.as_ref())
        {
            send_presence(
                pane,
                &next.host_id,
                next.card_id.as_deref(),
                next.terminal_id.as_deref(),
            );
        }
    }
    *last_sent_slot().lock().unwrap_or_else(|e| e.into_inner()) = desired;
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FocusTarget {
    host_id: String,
    project_id: Option<String>,
    focused: bool,
}

fn is_project_focused_page(page: &str) -> bool {
    matches!(
        page,
        "board"
            | "card"
            | "new-card"
            | "review"
            | "github-repository"
            | "overview"
            | "terminals"
            | "terminal"
    )
}

fn last_focus_slot() -> &'static Mutex<Option<FocusTarget>> {
    static FOCUS: OnceLock<Mutex<Option<FocusTarget>>> = OnceLock::new();
    FOCUS.get_or_init(Default::default)
}

fn send_focus(host_id: &str, project_id: Option<&str>, focused: bool) {
    if !crate::backend::is_connected() {
        return;
    }
    let payload = json!({
        "host_id": host_id,
        "project_id": project_id,
        "focused": focused,
    });
    let _ = crate::routed_call("app.focus", payload, None);
}

fn flush_focus_sync(next: FocusTarget) {
    if !crate::backend::is_connected() {
        return;
    }
    let prev = {
        let mut slot = last_focus_slot().lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref() == Some(&next) {
            return;
        }
        slot.replace(next.clone())
    };
    if let Some(prev) = prev
        && prev.host_id != next.host_id
        && prev.focused
    {
        send_focus(&prev.host_id, None, false);
    }
    send_focus(&next.host_id, next.project_id.as_deref(), next.focused);
}

pub fn init(ui: Ui) {
    if !crate::backend::is_connected() {
        return;
    }
    effect(move || {
        let _ = (
            ui.window_size.get(),
            ui.narrow.get(),
            ui.terminal_sidebar.get(),
            ui.terminal_width.get(),
            ui.page.get(),
        );
        let _ = ui
            .utility
            .with(|v| v["preferences"]["terminal_font_size"].as_u64());
        let next = crate::terminals::launch_terminal_size(ui, false);
        *preferred_terminal_size_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = next;
    });
    let current_focus = computed(move || {
        let ready = ui.snapshot_ready.get();
        let page = ui.page.get();
        let raw_project = ui.project.get();
        let pid = raw_project.trim();
        let active = ready && lifecycle() == Lifecycle::Active;
        let project_id = (!pid.is_empty()).then(|| pid.to_owned());
        let host_id = project_id
            .as_deref()
            .filter(|_| ready)
            .map(|id| {
                ui.snapshot
                    .with_untracked(|s| s.project_host(id).to_owned())
            })
            .unwrap_or_else(|| "local".to_owned());
        let focused = active && project_id.is_some() && is_project_focused_page(&page);
        FocusTarget {
            host_id,
            project_id,
            focused,
        }
    });
    effect(move || {
        let next = current_focus.get();
        ui.spawn(async move {
            let _ = blocking(move || flush_focus_sync(next)).await;
        });
    });

    let current_target = computed(move || {
        if !ui.snapshot_ready.get() || lifecycle() != Lifecycle::Active {
            return [None, None];
        }
        let target = |pane: Ui| {
            if !pane.is_pane_visible() {
                return None;
            }
            let page = pane.page.get();
            let card = pane.card.get();
            let card_open = pane.card_terminal_open.get();
            let card_tab = pane.card_tab.get();
            let terminal = pane.terminal_selection.get();
            let narrow = pane.narrow.get();
            let sidebar = pane.terminal_sidebar.get();
            pane.snapshot.with_untracked(|s| {
                resolve_presence(
                    s, &page, &card, card_open, &card_tab, &terminal, narrow, sidebar, true,
                )
            })
        };
        [target(ui), ui.other_visible_pane().and_then(target)]
    });

    effect(move || {
        let next = current_target.get();
        let changed = {
            let mut slot = active_target_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *slot == next {
                false
            } else {
                *slot = next;
                true
            }
        };
        if changed {
            ui.spawn(async move {
                let _ = blocking(move || flush_presence_sync(false)).await;
            });
        }
    });

    set_interval(Duration::from_secs(10), move || {
        if lifecycle() != Lifecycle::Active {
            return;
        }
        let has_target = active_target_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(Option::is_some);
        if has_target {
            ui.spawn(async move {
                let _ = blocking(move || flush_presence_sync(true)).await;
            });
        }
    });
}

#[cfg(feature = "local-host")]
pub(crate) fn clear_blocking() {
    *active_target_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = [None, None];
    flush_presence_sync(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_presence_covers_card_split_collapsed_terminals_narrow_and_blur() {
        let mut s = Snapshot::default();
        s.entity_hosts.insert("card-1".into(), "remote-a".into());
        s.entity_hosts.insert("term-2".into(), "remote-b".into());

        // Card open with split pane collapsed still protects the Card's managed terminals.
        assert_eq!(
            resolve_presence(&s, "card", "card-1", false, "t1", "", false, false, true),
            Some(PresenceTarget {
                host_id: "remote-a".into(),
                card_id: Some("card-1".into()),
                terminal_id: None,
            })
        );

        // Card open with split pane expanded protects both Card and active split terminal.
        assert_eq!(
            resolve_presence(&s, "card", "card-1", true, "t1", "", false, false, true),
            Some(PresenceTarget {
                host_id: "remote-a".into(),
                card_id: Some("card-1".into()),
                terminal_id: Some("t1".into()),
            })
        );

        // Terminals page protects the selected terminal on its owning host.
        assert_eq!(
            resolve_presence(&s, "terminals", "", false, "", "term-2", false, true, true),
            Some(PresenceTarget {
                host_id: "remote-b".into(),
                card_id: None,
                terminal_id: Some("term-2".into()),
            })
        );

        // Narrow sidebar covering the terminal canvas drops terminal presence protection.
        assert_eq!(
            resolve_presence(&s, "terminals", "", false, "", "term-2", true, true, true),
            None
        );

        // Board page or blurred/inactive window releases presence protection.
        assert_eq!(
            resolve_presence(
                &s, "board", "card-1", true, "t1", "term-2", false, false, true
            ),
            None
        );
        assert_eq!(
            resolve_presence(&s, "card", "card-1", true, "t1", "", false, false, false),
            None
        );
    }
}
