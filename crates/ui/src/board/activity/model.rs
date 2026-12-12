//! Fixed-order Project tab strip model, attention counts, and scroll reveal helpers.
//! Overview owns actionable-state classification; events never rank Projects.
use canban_types::Snapshot;
use std::collections::{BTreeMap, BTreeSet};

pub const TAB_MIN_WIDTH: f32 = 96.;
pub const TAB_MAX_WIDTH: f32 = 220.;
pub const PICKER_WIDTH_COMPACT: f32 = 30.;
pub const PICKER_WIDTH_OVERFLOW: f32 = 58.;
pub const STRIP_CHROME_OVERHEAD: f32 = 16.;

#[derive(Clone, Debug, PartialEq)]
pub struct VisibleTabs {
    pub rows: Vec<Summary>,
    pub hidden_count: usize,
    pub tab_max_w: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub id: String,
    pub name: String,
    pub directory: String,
    pub host: Option<String>,
    pub offline: bool,
    pub created_at: u64,
    /// Unique active Cards with unread updates or unresolved user actions.
    pub attention: usize,
    pub pending: bool,
}

impl Summary {
    pub fn display_name(&self) -> String {
        match &self.host {
            Some(host) => format!("{} · {host}", self.name),
            None => self.name.clone(),
        }
    }

    pub fn tooltip(&self) -> String {
        let mut lines = Vec::new();
        let mut head = self.display_name();
        if self.offline {
            head.push_str(" (offline)");
        }
        lines.push(head);
        if self.attention > 0 {
            lines.push(format!("Cards with updates: {}", self.attention));
        }
        if !self.directory.is_empty() {
            lines.push(self.directory.clone());
        }
        lines.join("\n")
    }
}

pub fn projects(snapshot: &Snapshot) -> Vec<Summary> {
    let reminders = canban_notifications::reminders(snapshot);
    let hosts = snapshot
        .projects
        .iter()
        .map(|p| {
            let hid = snapshot.project_host(&p.id);
            let label = snapshot.project_host_badge(&p.id);
            let offline = snapshot.is_host_offline(hid);
            (p.id.clone(), (label, offline))
        })
        .collect::<BTreeMap<_, _>>();
    projects_from_reminders_with_hosts(&snapshot.projects, &reminders, &hosts)
}

pub fn projects_from_reminders_with_hosts(
    project_list: &[canban_types::Project],
    reminders: &[canban_notifications::Reminder],
    hosts: &BTreeMap<String, (Option<String>, bool)>,
) -> Vec<Summary> {
    let mut cards = BTreeMap::<String, BTreeSet<String>>::new();
    for item in reminders {
        cards
            .entry(item.project_id.clone())
            .or_default()
            .insert(item.card_id.clone());
    }
    let mut result = project_list
        .iter()
        .map(|p| {
            let (host, offline) = hosts.get(&p.id).cloned().unwrap_or((None, false));
            Summary {
                id: p.id.clone(),
                name: p.name.clone(),
                directory: p.directory.clone(),
                host,
                offline,
                created_at: p.created_at,
                attention: cards.get(&p.id).map(BTreeSet::len).unwrap_or(0),
                pending: reminders.iter().any(|i| i.project_id == p.id && i.pending),
            }
        })
        .collect::<Vec<_>>();
    result.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    result
}

pub fn tab_width(row: &Summary) -> f32 {
    // Width depends only on display_name (never on attention), reserving room for the
    // badge so reminder count updates never shift neighboring project tabs.
    let name_w: f32 = row
        .display_name()
        .chars()
        .map(|c| if c.is_ascii() { 7.5 } else { 13. })
        .sum();
    (name_w + 64.).clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH)
}

pub fn max_tab_width(strip_container_width: f32) -> f32 {
    if strip_container_width <= 0. {
        TAB_MAX_WIDTH
    } else {
        (strip_container_width - 110.).clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH)
    }
}

pub fn visible_tabs(
    rows: &[Summary],
    selected_id: &str,
    available_no_badge: f32,
    available_with_badge: f32,
    max_tab_w: f32,
) -> VisibleTabs {
    if rows.is_empty() {
        return VisibleTabs {
            rows: Vec::new(),
            hidden_count: 0,
            tab_max_w: max_tab_w,
        };
    }

    let total_w: f32 = rows.iter().map(|r| tab_width(r).min(max_tab_w)).sum();
    if available_no_badge > 0. && total_w <= available_no_badge {
        return VisibleTabs {
            rows: rows.to_vec(),
            hidden_count: 0,
            tab_max_w: max_tab_w,
        };
    }

    let tab_cap = if available_with_badge > 0. {
        max_tab_w.min(available_with_badge.max(48.))
    } else {
        max_tab_w.min(TAB_MIN_WIDTH)
    };
    if available_no_badge <= 0. {
        let chosen = rows
            .iter()
            .find(|r| r.id == selected_id)
            .or_else(|| rows.first())
            .cloned()
            .into_iter()
            .collect::<Vec<_>>();
        let hidden_count = rows.len().saturating_sub(chosen.len());
        return VisibleTabs {
            rows: chosen,
            hidden_count,
            tab_max_w: tab_cap,
        };
    }
    let budget = available_with_badge.max(tab_cap);

    let mut end = 0;
    let mut used = 0_f32;
    for r in rows {
        let w = tab_width(r).min(tab_cap);
        if end == 0 || used + w <= budget {
            used += w;
            end += 1;
        } else {
            break;
        }
    }

    let selected_idx = rows.iter().position(|r| r.id == selected_id);
    let visible = match selected_idx {
        Some(sel) if sel >= end => {
            let mut start = sel;
            let mut used = tab_width(&rows[sel]).min(tab_cap);
            while start > 0 {
                let w = tab_width(&rows[start - 1]).min(tab_cap);
                if used + w <= budget {
                    used += w;
                    start -= 1;
                } else {
                    break;
                }
            }
            rows[start..=sel].to_vec()
        }
        _ => rows[..end].to_vec(),
    };

    let hidden_count = rows.len().saturating_sub(visible.len());
    VisibleTabs {
        rows: visible,
        hidden_count,
        tab_max_w: tab_cap,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn reveal_scroll_x(
    rows: &[Summary],
    selected_id: &str,
    viewport_width: f32,
    current_scroll_x: f32,
    max_tab_w: f32,
) -> Option<f32> {
    if viewport_width <= 0. || rows.is_empty() {
        return None;
    }
    let mut total_w = 0_f32;
    let mut selected_span = None;
    for r in rows {
        let w = tab_width(r).min(max_tab_w);
        if r.id == selected_id && selected_span.is_none() {
            selected_span = Some((total_w, w));
        }
        total_w += w;
    }
    let (tab_start, tab_w) = selected_span?;
    let max_scroll = (total_w - viewport_width).max(0.);
    if max_scroll <= 0. {
        return if current_scroll_x > 0.5 {
            Some(0.)
        } else {
            None
        };
    }
    let scroll_x = current_scroll_x.clamp(0., max_scroll);
    let tab_end = tab_start + tab_w;
    if tab_w > viewport_width {
        let target = tab_start.clamp(0., max_scroll);
        return ((target - scroll_x).abs() > 0.5).then_some(target);
    }
    if tab_start >= scroll_x - 0.5 && tab_end <= scroll_x + viewport_width + 0.5 {
        return None;
    }
    if tab_start < scroll_x {
        Some(tab_start.clamp(0., max_scroll))
    } else {
        Some((tab_end - viewport_width).clamp(0., max_scroll))
    }
}

#[cfg(test)]
mod tests;
