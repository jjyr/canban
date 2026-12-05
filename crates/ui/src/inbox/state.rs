//! Window-local Daily Inbox state, lazy terminal/GitHub previews, inline replies, and optimistic triage.
use crate::presenter::*;
use canban_notifications::{
    DailyInbox, GitHubInboxNotification, GitHubProjectStack, GitHubStackItem, InboxTerminalWork,
    defer_presets,
};
use canban_types::{GitHubReference, InboxEntry};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const MAX_DETAIL_CACHE: usize = 128;
const MAX_TERM_PREVIEW_CACHE: usize = 48;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitHubItemDetail {
    pub body: String,
    pub author_login: Option<String>,
    pub author_avatar_url: Option<String>,
    pub state: String,
    pub merged: bool,
    pub draft: bool,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
    pub changed_files: Option<u32>,
    pub comments_count: Option<u32>,
    pub labels: Vec<String>,
    pub ci_state: Option<String>,
    pub ci_passed: u32,
    pub ci_total: u32,
    pub failed_checks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyTarget {
    Card {
        card_id: String,
        label: String,
    },
    Terminal {
        terminal_id: String,
        label: String,
    },
    GitHub {
        key: String,
        repository: String,
        kind: String,
        number: u64,
        url: String,
        label: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalPreviewState {
    pub lines: Vec<String>,
    pub source: String,
    pub cwd: Option<String>,
    pub loading: bool,
    pub fetched_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoBatch {
    pub label: String,
    pub keys: Vec<String>,
    pub epoch: u64,
}

#[derive(Clone, Copy)]
pub struct State {
    pub drawer: Signal<String>,
    /// Optional KPI focus filter (`""`, `"waiting"`, `"merge"`, `"agents"`, `"shipped"`).
    pub focus_filter: Signal<String>,
    pub schedule_expanded: Signal<bool>,
    pub expanded_stacks: Signal<BTreeSet<String>>,
    pub expanded_terminals: Signal<BTreeSet<String>>,
    pub expanded_github_items: Signal<BTreeSet<String>>,
    pub github_notifications: Signal<Vec<GitHubInboxNotification>>,
    pub github_loading: Signal<bool>,
    pub github_error: Signal<String>,
    pub github_item_details: Signal<BTreeMap<String, GitHubItemDetail>>,
    pub github_item_loading: Signal<BTreeSet<String>>,
    pub terminal_previews: Signal<BTreeMap<String, TerminalPreviewState>>,
    pub reply_target: Signal<Option<ReplyTarget>>,
    pub reply_draft: Signal<String>,
    pub reply_sending: Signal<bool>,
    reply_generation: Signal<u64>,
    pub(crate) pending_triage: Signal<BTreeMap<String, Option<InboxEntry>>>,
    pub undo_banner: Signal<Option<UndoBatch>>,
    pub undo_epoch: Signal<u64>,
    pub gh_epoch: Signal<u64>,
    /// Set to `true` by the mobile shell while the `Inbox` tab is active so shared
    /// GitHub notification hydration and PR detail prefetching work without `ui.page`.
    pub mobile_active: Signal<bool>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> Self {
        Self {
            drawer: signal("today".into()),
            focus_filter: signal(String::new()),
            schedule_expanded: signal(false),
            expanded_stacks: signal(BTreeSet::new()),
            expanded_terminals: signal(BTreeSet::new()),
            expanded_github_items: signal(BTreeSet::new()),
            github_notifications: signal(Vec::new()),
            github_loading: signal(false),
            github_error: signal(String::new()),
            github_item_details: signal(BTreeMap::new()),
            github_item_loading: signal(BTreeSet::new()),
            terminal_previews: signal(BTreeMap::new()),
            reply_target: signal(None),
            reply_draft: signal(String::new()),
            reply_sending: signal(false),
            reply_generation: signal(0),
            pending_triage: signal(BTreeMap::new()),
            undo_banner: signal(None),
            undo_epoch: signal(0),
            gh_epoch: signal(0),
            mobile_active: signal(false),
        }
    }
}

pub fn local_tz_offset_secs() -> i64 {
    local_tz_offset_secs_at(canban_types::now())
}

pub(crate) fn local_tz_offset_secs_at(now_ms: u64) -> i64 {
    chrono::DateTime::from_timestamp_millis(now_ms as i64).map_or(0, |time| {
        i64::from(
            time.with_timezone(&chrono::Local)
                .offset()
                .local_minus_utc(),
        )
    })
}

pub fn cutoff_minutes_from_utility(v: &Value) -> u16 {
    v["preferences"]["inbox_cutoff_minutes"]
        .as_u64()
        .filter(|&m| m < 1440)
        .map(|m| m as u16)
        .unwrap_or(0)
}

pub fn format_cutoff(minutes: u16) -> String {
    let h = minutes / 60;
    let m = minutes % 60;
    format!("{h:02}:{m:02}")
}

pub fn init(ui: Ui) {
    // Hydrate GitHub notifications on startup/connect AND whenever the user visits Inbox or gh state changes,
    // so the Inbox badge accurately reflects unread GitHub mentions/reviews immediately.
    effect(move || {
        let _ = ui.inbox.gh_epoch.get();
        let on_inbox = ui.page.get() == "inbox" || ui.inbox.mobile_active.get();
        let gh_connected = ui
            .github
            .gh_status
            .with(|s| s["state"].as_str() == Some("connected"));
        if ui.has_rpc_dispatcher() && (on_inbox || gh_connected) {
            untracked(|| {
                let empty = ui.inbox.github_notifications.with_untracked(Vec::is_empty);
                if on_inbox || empty {
                    refresh_github_notifications(ui, false);
                }
            });
        }
    });

    // Prefetch structured PR/Issue metadata (avatar, CI, comment count, labels) for visible
    // Daily Briefing GitHub items (bounded, cached by AppServer).
    effect(move || {
        let on_inbox = ui.page.get() == "inbox" || ui.inbox.mobile_active.get();
        if !on_inbox || !crate::backend::is_connected() {
            return;
        }
        let inbox = ui.daily_inbox.get();
        let expanded = ui.inbox.expanded_stacks.get();
        untracked(|| {
            prefetch_visible_github_details(ui, &inbox, &expanded);
        });
    });
}

fn parse_rfc3339_ms(raw: &str) -> u64 {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .and_then(|dt| u64::try_from(dt.timestamp_millis()).ok())
        .unwrap_or(0)
}

fn friendly_gh_reason(raw: &str) -> String {
    match raw {
        "review_requested" => "Review requested".into(),
        "mention" => "@mention".into(),
        "team_mention" => "Team mention".into(),
        "assign" => "Assigned".into(),
        "author" => "Author".into(),
        "comment" => "Comment".into(),
        "ci_activity" => "CI activity".into(),
        "state_change" => "State change".into(),
        "subscribed" => "Subscribed".into(),
        other if !other.is_empty() => other.replace('_', " "),
        _ => "Notification".into(),
    }
}

pub fn parse_github_browse_notifications(payload: &Value) -> Vec<GitHubInboxNotification> {
    let Some(rows) = payload["items"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows {
        let item = &row["item"];
        let thread_id = item["id"].as_str().unwrap_or("").trim();
        if thread_id.is_empty() {
            continue;
        }
        let repo = item["repository"]["full_name"]
            .as_str()
            .or_else(|| row["reference"]["repository"].as_str())
            .unwrap_or("")
            .trim();
        if repo.is_empty() {
            continue;
        }
        let title = item["subject"]["title"]
            .as_str()
            .unwrap_or("GitHub notification")
            .trim()
            .to_owned();
        let kind = row["reference"]["kind"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| match item["subject"]["type"].as_str() {
                Some("PullRequest") => "pr".into(),
                Some("Commit") => "commit".into(),
                _ => "issue".into(),
            });
        let number = row["reference"]["number"].as_u64();
        let url = row["reference"]["url"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://github.com/{repo}"));
        let reason = friendly_gh_reason(item["reason"].as_str().unwrap_or(""));
        let unread = item["unread"].as_bool().unwrap_or(true);
        let updated_at_ms = item["updated_at"]
            .as_str()
            .map(parse_rfc3339_ms)
            .unwrap_or(0);
        let author = item["subject"]["latest_comment_author"]
            .as_str()
            .or_else(|| item["author"]["login"].as_str())
            .map(str::to_owned);
        let linked = row["cards"].as_array().and_then(|arr| {
            arr.iter()
                .find(|c| c["archived"] != true)
                .or_else(|| arr.first())
        });
        let linked_card_id = linked.and_then(|c| c["id"].as_str()).map(str::to_owned);
        let linked_card_number = linked.and_then(|c| c["number"].as_u64());
        out.push(GitHubInboxNotification {
            thread_id: thread_id.to_owned(),
            repository: repo.to_owned(),
            kind,
            number,
            title,
            reason,
            unread,
            updated_at_ms,
            url,
            author,
            body: None,
            linked_card_id,
            linked_card_number,
        });
    }
    out
}

pub fn refresh_github_notifications(ui: Ui, refresh: bool) {
    if !ui.has_rpc_dispatcher() || ui.inbox.github_loading.get_untracked() {
        return;
    }
    batch(|| {
        ui.inbox.github_loading.set(true);
        ui.inbox.github_error.set(String::new());
    });
    ui.spawn(async move {
        let result = ui
            .call_local_in_window(
                "github.browse",
                json!({
                    "kind": "notifications", "state": "inbox", "relation": "all",
                    "page": 1, "refresh": refresh,
                }),
            )
            .await;
        batch(|| {
            match result {
                Ok(value) => {
                    let _ = ui
                        .inbox
                        .github_notifications
                        .try_set(parse_github_browse_notifications(&value));
                }
                Err(error) => {
                    let _ = ui.inbox.github_error.try_set(format!("{error:#}"));
                }
            }
            let _ = ui.inbox.github_loading.try_set(false);
        });
    });
}

fn parse_github_item_detail(overview: &Value, checks: Option<&Value>) -> GitHubItemDetail {
    let data = &overview["data"];
    let body = data["body"]
        .as_str()
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let author_login = data["user"]["login"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let author_avatar_url = data["user"]["avatar_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let state = data["state"].as_str().unwrap_or("").to_owned();
    let merged = data["merged"].as_bool().unwrap_or(false)
        || data["merged_at"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
    let draft = data["draft"].as_bool().unwrap_or(false);
    let head_ref = data["head"]["ref"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let base_ref = data["base"]["ref"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let additions = data["additions"].as_u64().map(|n| n as u32);
    let deletions = data["deletions"].as_u64().map(|n| n as u32);
    let changed_files = data["changed_files"].as_u64().map(|n| n as u32);
    let comments_count = match (data["comments"].as_u64(), data["review_comments"].as_u64()) {
        (Some(c), Some(rc)) => Some((c + rc) as u32),
        (Some(c), None) => Some(c as u32),
        (None, Some(rc)) => Some(rc as u32),
        (None, None) => None,
    };
    let labels = data["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str().map(str::trim))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();

    let (ci_state, ci_passed, ci_total, failed_checks) =
        if let Some(runs) = checks.and_then(|c| c["data"]["check_runs"].as_array()) {
            let mut total = 0u32;
            let mut passed = 0u32;
            let mut running = 0u32;
            let mut failed = Vec::new();
            for run in runs {
                total += 1;
                let status = run["status"].as_str().unwrap_or("");
                let conclusion = run["conclusion"].as_str().unwrap_or("");
                if status != "completed" {
                    running += 1;
                } else if matches!(conclusion, "success" | "neutral" | "skipped") {
                    passed += 1;
                } else {
                    let name = run["name"].as_str().unwrap_or("check").to_owned();
                    failed.push(name);
                }
            }
            let st = if !failed.is_empty() {
                Some("failure".into())
            } else if running > 0 {
                Some("running".into())
            } else if total > 0 {
                Some("success".into())
            } else {
                Some("none".into())
            };
            (st, passed, total, failed)
        } else {
            (None, 0, 0, Vec::new())
        };

    GitHubItemDetail {
        body,
        author_login,
        author_avatar_url,
        state,
        merged,
        draft,
        head_ref,
        base_ref,
        additions,
        deletions,
        changed_files,
        comments_count,
        labels,
        ci_state,
        ci_passed,
        ci_total,
        failed_checks,
    }
}

pub fn prefetch_visible_github_details(
    ui: Ui,
    inbox: &DailyInbox,
    expanded_stacks: &BTreeSet<String>,
) {
    let mut budget = 14usize;
    let mut try_load = |item: &GitHubStackItem| {
        if budget == 0 || item.number.is_none() {
            return;
        }
        let cached = ui
            .inbox
            .github_item_details
            .with_untracked(|m| m.contains_key(&item.key));
        let loading = ui
            .inbox
            .github_item_loading
            .with_untracked(|s| s.contains(&item.key));
        if !cached && !loading {
            budget -= 1;
            load_github_item_detail(ui, item);
        }
    };
    for ny in &inbox.needs_you {
        if let canban_notifications::NeedsYouKind::GitHub { item, .. } = &ny.kind {
            try_load(item);
        }
    }
    for stack in &inbox.github_stacks {
        for item in &stack.items {
            try_load(item);
        }
    }
    for stack in &inbox.github_watching {
        if expanded_stacks.contains(&stack.stack_id) {
            for item in stack.items.iter().take(12) {
                try_load(item);
            }
        }
    }
    if expanded_stacks.contains("earlier-carryover-stack") {
        for item in inbox.earlier_github.iter().take(10) {
            try_load(item);
        }
    }
}

pub fn toggle_github_item(ui: Ui, item: &GitHubStackItem) {
    let key = item.key.clone();
    let was_open = ui
        .inbox
        .expanded_github_items
        .with_untracked(|s| s.contains(&key));
    if was_open {
        ui.inbox.expanded_github_items.update(|s| {
            s.remove(&key);
        });
    } else {
        ui.inbox.expanded_github_items.update(|s| {
            s.insert(key);
        });
        load_github_item_detail(ui, item);
    }
}

pub fn collapse_github_item(ui: Ui, key: &str) {
    ui.inbox.expanded_github_items.update(|s| {
        s.remove(key);
    });
}

pub fn load_github_item_detail(ui: Ui, item: &GitHubStackItem) {
    if ui
        .inbox
        .github_item_details
        .with_untracked(|m| m.contains_key(&item.key))
    {
        return;
    }
    if ui
        .inbox
        .github_item_loading
        .with_untracked(|s| s.contains(&item.key))
    {
        return;
    }
    let Some(number) = item.number else {
        return;
    };
    if !ui.has_rpc_dispatcher() {
        return;
    }
    let key = item.key.clone();
    let is_pr = item.kind == "pr";
    let reference = GitHubReference {
        repository: item.repository.clone(),
        kind: item.kind.clone(),
        number: Some(number),
        sha: None,
        url: item.url.clone(),
    };
    ui.inbox.github_item_loading.update(|s| {
        s.insert(key.clone());
    });
    ui.spawn(async move {
        let overview = ui
            .call_local_in_window(
                "github.detail",
                json!({
                    "reference": reference, "section": "overview", "refresh": false,
                }),
            )
            .await;
        let checks = if is_pr
            && let Ok(overview) = &overview
            && let Some(sha) = overview["data"]["head"]["sha"].as_str()
            && sha.len() == 40
            && sha.bytes().all(|b| b.is_ascii_hexdigit())
        {
            ui.call_local_in_window(
                "github.detail",
                json!({
                    "reference": reference, "section": "checks", "head": sha, "refresh": false,
                }),
            )
            .await
            .ok()
        } else {
            None
        };
        batch(|| {
            ui.inbox.github_item_loading.update(|loading| {
                loading.remove(&key);
            });
            if let Ok(overview) = overview {
                ui.inbox.github_item_details.update(|details| {
                    if details.len() >= MAX_DETAIL_CACHE
                        && let Some(first) = details.keys().next().cloned()
                    {
                        details.remove(&first);
                    }
                    details.insert(key, parse_github_item_detail(&overview, checks.as_ref()));
                });
            }
        });
    });
}

pub fn prefetch_agent_terminal_previews(ui: Ui) {
    let inbox = ui.daily_inbox.get_untracked();
    for term in inbox.agent_terminals.iter().take(12) {
        let should_fetch = ui.inbox.terminal_previews.with_untracked(|m| {
            m.get(&term.terminal_id).is_none_or(|p| {
                !p.loading && canban_types::now().saturating_sub(p.fetched_at) > 15_000
            })
        });
        if should_fetch {
            fetch_terminal_preview(ui, term.terminal_id.clone(), 16);
        }
    }
}

pub fn fetch_terminal_preview(ui: Ui, terminal_id: String, lines: u64) {
    let Some(backend) = crate::backend::get() else {
        return;
    };
    ui.inbox.terminal_previews.update(|m| {
        if m.len() >= MAX_TERM_PREVIEW_CACHE
            && let Some(first) = m.keys().next().cloned()
        {
            m.remove(&first);
        }
        let entry = m
            .entry(terminal_id.clone())
            .or_insert(TerminalPreviewState {
                lines: Vec::new(),
                source: String::new(),
                cwd: None,
                loading: true,
                fetched_at: 0,
            });
        entry.loading = true;
    });
    let tid = terminal_id.clone();
    ui.spawn(async move {
        let res = blocking(move || {
            backend.call_routed(
                "terminal.preview",
                json!({ "terminal_id": tid, "lines": lines }),
                None,
            )
        })
        .await;
        let now_ms = canban_types::now();
        ui.inbox.terminal_previews.update(|m| {
            let entry = m.entry(terminal_id).or_insert(TerminalPreviewState {
                lines: Vec::new(),
                source: String::new(),
                cwd: None,
                loading: false,
                fetched_at: now_ms,
            });
            entry.loading = false;
            entry.fetched_at = now_ms;
            if let Ok(Ok(val)) = res {
                entry.lines = val["lines"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                entry.source = val["source"].as_str().unwrap_or("").to_owned();
                entry.cwd = val["cwd"].as_str().map(str::to_owned);
            }
        });
    });
}

pub(crate) fn project_triage(
    entries: &mut Vec<InboxEntry>,
    changes: &BTreeMap<String, Option<InboxEntry>>,
) {
    entries.retain(|entry| !changes.contains_key(&entry.id));
    entries.extend(changes.values().flatten().cloned());
}

pub(crate) fn is_triaged_out(
    ui: Ui,
    snapshot: &canban_types::Snapshot,
    key: &str,
    now_ms: u64,
    watermark: Option<u64>,
) -> bool {
    ui.inbox.pending_triage.with(|pending| {
        if let Some(entry) = pending.get(key) {
            canban_notifications::inbox_entry_is_triaged_out(entry.as_ref(), now_ms, watermark)
        } else {
            canban_notifications::is_triaged_out(snapshot, key, now_ms, watermark)
        }
    })
}

fn show_undo_banner(ui: Ui, label: String, keys: Vec<String>) -> u64 {
    let epoch = ui.inbox.undo_epoch.get_untracked().wrapping_add(1);
    batch(|| {
        ui.inbox.undo_epoch.set(epoch);
        ui.inbox
            .undo_banner
            .set(Some(UndoBatch { label, keys, epoch }));
    });
    epoch
}

fn expire_undo_banner(ui: Ui, epoch: u64) {
    // The clicked row can be disposed as soon as triage is projected.
    ui.owner.run(|| {
        set_timeout(std::time::Duration::from_secs(4), move || {
            if ui.inbox.undo_epoch.try_get() == Some(epoch) {
                let _ = ui.inbox.undo_banner.try_set(None);
            }
        });
    });
}

fn triage_items(
    ui: Ui,
    patches: Vec<Value>,
    undo_label: Option<String>,
    success_notice: Option<&'static str>,
) {
    if ui
        .pending_methods
        .with_untracked(|methods| methods.contains("inbox.triage"))
    {
        return;
    }
    let now_ms = ui.now_ms();
    let changes: BTreeMap<_, _> = patches
        .iter()
        .filter_map(|patch| {
            let id = patch["id"].as_str()?.to_owned();
            let state = patch["state"].as_str()?;
            let entry = (state != "active").then(|| InboxEntry {
                id: id.clone(),
                state: state.to_owned(),
                defer_until: patch["defer_until"].as_u64(),
                day_start_ms: patch["day_start_ms"].as_u64(),
                watermark: patch["watermark"].as_u64(),
                updated_at: now_ms,
            });
            Some((id, entry))
        })
        .collect();
    if changes.is_empty() {
        return;
    }
    let connected = ui.has_rpc_dispatcher();
    let undo_epoch = batch(|| {
        if connected {
            ui.inbox.pending_triage.set(changes.clone());
        } else {
            ui.snapshot
                .update(|s| project_triage(&mut s.inbox_entries, &changes));
        }
        undo_label.map(|label| show_undo_banner(ui, label, changes.keys().cloned().collect()))
    });
    if !connected {
        if let Some(epoch) = undo_epoch {
            expire_undo_banner(ui, epoch);
        }
        if let Some(notice) = success_notice {
            ui.notify(notice);
        }
        return;
    }
    dispatch_complete(
        ui,
        "inbox.triage",
        json!({ "items": patches }),
        move |res| {
            batch(|| {
                ui.inbox.pending_triage.set(BTreeMap::new());
                match res {
                    Ok(val) => {
                        let saved: Vec<InboxEntry> = val["entries"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| serde_json::from_value(v.clone()).ok())
                            .collect();
                        let removed_ids: Vec<_> = changes
                            .into_iter()
                            .filter_map(|(id, entry)| entry.is_none().then_some(id))
                            .collect();
                        let removed_at = ui.now_ms();
                        let _ = ui.committed_writes.try_with(|writes| {
                            writes.record_inbox_entries(&saved, &removed_ids, removed_at);
                            ui.snapshot
                                .update(|snapshot| writes.overlay_inbox_entries(snapshot));
                        });
                        if let Some(epoch) = undo_epoch {
                            expire_undo_banner(ui, epoch);
                        }
                        if let Some(notice) = success_notice {
                            ui.notify(notice);
                        }
                    }
                    Err(_) => {
                        ui.inbox.undo_banner.update(|banner| {
                            if banner
                                .as_ref()
                                .is_some_and(|undo| Some(undo.epoch) == undo_epoch)
                            {
                                *banner = None;
                            }
                        });
                    }
                }
            });
        },
    );
}

pub fn undo_last(ui: Ui) {
    if ui
        .pending_methods
        .with_untracked(|methods| methods.contains("inbox.triage"))
    {
        return;
    }
    let Some(batch_undo) = ui.inbox.undo_banner.get_untracked() else {
        return;
    };
    ui.inbox.undo_banner.set(None);
    let patches: Vec<Value> = batch_undo
        .keys
        .into_iter()
        .map(|id| json!({ "id": id, "state": "active" }))
        .collect();
    triage_items(ui, patches, None, Some("Undone"));
}

pub fn restore_item(ui: Ui, key: String) {
    triage_items(
        ui,
        vec![json!({ "id": key, "state": "active" })],
        None,
        Some("Restored to Inbox"),
    );
}

pub fn pin_to_today(ui: Ui, key: String, day_start_ms: u64, watermark: Option<u64>) {
    triage_items(
        ui,
        vec![json!({
            "id": key,
            "state": "pinned_today",
            "day_start_ms": day_start_ms,
            "watermark": watermark,
        })],
        Some("Added to Today".into()),
        None,
    );
}

pub fn dismiss_items(ui: Ui, items: Vec<(String, Option<u64>)>, label: String) {
    let day_start = ui.daily_inbox.get_untracked().day_start_ms;
    let patches: Vec<Value> = items
        .into_iter()
        .map(|(id, wm)| {
            json!({
                "id": id,
                "state": "dismissed",
                "day_start_ms": day_start,
                "watermark": wm,
            })
        })
        .collect();
    triage_items(ui, patches, Some(label), None);
}

pub const CUTOFF_OPTIONS: &[(u16, &str)] = &[
    (0, "00:00 · Calendar day"),
    (4 * 60, "04:00 · Late night"),
    (6 * 60, "06:00 · Early morning"),
    (9 * 60, "09:00 · Workday start"),
    (10 * 60, "10:00 · Late morning"),
];

pub fn apply_defer(
    ui: Ui,
    items: Vec<(String, Option<u64>)>,
    until_ms: u64,
    subject: &str,
    preset_label: &str,
) {
    if items.is_empty() {
        return;
    }
    let patches: Vec<Value> = items
        .iter()
        .map(|(id, wm)| {
            json!({
                "id": id,
                "state": "deferred",
                "defer_until": until_ms,
                "watermark": wm,
            })
        })
        .collect();
    triage_items(
        ui,
        patches,
        Some(format!("Deferred \"{subject}\" → {preset_label}")),
        None,
    );
}

pub fn open_defer_menu(ui: Ui, items: Vec<(String, Option<u64>)>, subject: String) {
    if items.is_empty() {
        return;
    }
    use nsh_core::element::desktop::{MenuItem, popup_menu};
    let cutoff = cutoff_minutes_from_utility(&ui.utility.get_untracked());
    let presets = defer_presets(canban_types::now(), local_tz_offset_secs(), cutoff);
    ui.spawn(async move {
        popup_menu(
            presets
                .into_iter()
                .map(|preset| {
                    let items = items.clone();
                    let subject = subject.clone();
                    let label_text = preset.label.clone();
                    let until = preset.until_ms;
                    MenuItem::new(preset.label).on_select(move || {
                        apply_defer(ui, items.clone(), until, &subject, &label_text);
                    })
                })
                .collect(),
        )
        .await;
    });
}

pub fn defer_remaining_all(ui: Ui) {
    let inbox = ui.daily_inbox.get_untracked();
    let items = inbox.remaining_triage_keys();
    if items.is_empty() {
        ui.notify("All caught up for today");
        return;
    }
    let count = items.len();
    open_defer_menu(ui, items, format!("remaining {count} items"));
}

pub fn open_cutoff_menu(ui: Ui) {
    use nsh_core::element::desktop::{MenuItem, popup_menu};
    let current = cutoff_minutes_from_utility(&ui.utility.get_untracked());
    ui.spawn(async move {
        popup_menu(
            CUTOFF_OPTIONS
                .iter()
                .map(|&(mins, label_text)| {
                    let prefix = if mins == current { "✓ " } else { "   " };
                    MenuItem::new(format!("{prefix}{label_text}")).on_select(move || {
                        crate::utilities::configure_preferences(
                            ui,
                            json!({ "inbox_cutoff_minutes": mins }),
                        );
                        ui.notify(format!("Day cutoff set to {}", format_cutoff(mins)));
                    })
                })
                .collect(),
        )
        .await;
    });
}

pub fn dismiss_github_item(ui: Ui, item: GitHubStackItem) {
    if let Some(tid) = item.thread_id.clone()
        && crate::backend::is_connected()
    {
        dispatch_complete(
            ui,
            "github.notification.done",
            json!({ "thread_id": tid }),
            |_| {},
        );
    }
    if let Some(cid) = item.card_id.clone()
        && item.read_sequence > 0
    {
        crate::overview::mark_card_read(ui, cid, item.read_sequence);
    }
    dismiss_items(
        ui,
        vec![(item.key, item.watermark)],
        format!("Marked read · {}", item.title),
    );
}

pub fn dismiss_github_stack(ui: Ui, stack: GitHubProjectStack) {
    let mut keys = Vec::new();
    for item in stack.items {
        if let Some(tid) = item.thread_id
            && crate::backend::is_connected()
        {
            dispatch_complete(
                ui,
                "github.notification.done",
                json!({ "thread_id": tid }),
                |_| {},
            );
        }
        if let Some(cid) = item.card_id
            && item.read_sequence > 0
        {
            crate::overview::mark_card_read(ui, cid, item.read_sequence);
        }
        keys.push((item.key, item.watermark));
    }
    let count = keys.len();
    dismiss_items(
        ui,
        keys,
        format!("Cleared GitHub · {} ({count})", stack.display_name),
    );
}

pub fn open_terminal_menu(ui: Ui, term: InboxTerminalWork) {
    use nsh_core::element::desktop::{MenuItem, popup_menu};
    let tid_open = term.terminal_id.clone();
    let cid_open = term.card_id.clone();
    let key_defer = term.key.clone();
    let key_hide = term.key.clone();
    let ts = term.timestamp_ms;
    let title_defer = term.title.clone();
    let title_hide = term.title.clone();
    let tid_close = term.terminal_id.clone();
    let title_close = term.title.clone();
    ui.spawn(async move {
        popup_menu(vec![
            MenuItem::new("Open Terminal").on_select(move || {
                if let Some(cid) = &cid_open {
                    ui.open_card_with_terminal(cid.clone(), Some(tid_open.clone()));
                } else {
                    ui.open_terminal(tid_open.clone());
                }
            }),
            MenuItem::new("Defer…").on_select(move || {
                open_defer_menu(ui, vec![(key_defer.clone(), Some(ts))], title_defer.clone());
            }),
            MenuItem::new("Hide from Today").on_select(move || {
                dismiss_items(
                    ui,
                    vec![(key_hide.clone(), Some(ts))],
                    format!("Hidden · {title_hide}"),
                );
            }),
            MenuItem::separator(),
            MenuItem::new("Terminate terminal").on_select(move || {
                close_terminal_from_inbox(ui, tid_close.clone(), title_close.clone());
            }),
        ])
        .await;
    });
}

pub fn close_terminal_from_inbox(ui: Ui, terminal_id: String, title: String) {
    if !crate::backend::is_connected() {
        dismiss_items(
            ui,
            vec![(format!("terminal:{terminal_id}"), None)],
            format!("Closed {title}"),
        );
        return;
    }
    ui.closing_terminals.update(|s| {
        s.insert(terminal_id.clone());
    });
    let tid = terminal_id.clone();
    dispatch_complete(
        ui,
        "terminal.close",
        json!({ "terminal_id": terminal_id }),
        move |res| {
            ui.closing_terminals.update(|s| {
                s.remove(&tid);
            });
            if res.is_ok() {
                ui.notify(format!("Closed {title}"));
            }
        },
    );
}

pub fn close_all_plain_shells(ui: Ui, shells: Vec<InboxTerminalWork>) {
    let count = shells.len();
    for shell in shells {
        close_terminal_from_inbox(ui, shell.terminal_id, shell.title);
    }
    ui.notify(format!("Closing {count} plain shells"));
}

pub fn toggle_stack(ui: Ui, id: String) {
    ui.inbox.expanded_stacks.update(|set| {
        if !set.remove(&id) {
            set.insert(id);
        }
    });
}

pub fn set_inline_reply_draft(ui: Ui, text: String) {
    batch(|| {
        ui.inbox
            .reply_generation
            .update(|generation| *generation = generation.wrapping_add(1));
        ui.inbox.reply_draft.set(text);
    });
}

fn set_reply_target(ui: Ui, target: Option<ReplyTarget>) {
    batch(|| {
        ui.inbox.reply_target.set(target);
        set_inline_reply_draft(ui, String::new());
    });
}

pub fn cancel_inline_reply(ui: Ui) {
    set_reply_target(ui, None);
}

pub fn start_inline_reply(ui: Ui, target: ReplyTarget) {
    let same = ui
        .inbox
        .reply_target
        .with_untracked(|active| active.as_ref() == Some(&target));
    set_reply_target(ui, (!same).then_some(target));
}

pub fn submit_inline_reply(ui: Ui) {
    let Some(target) = ui.inbox.reply_target.get_untracked() else {
        return;
    };
    let text = ui.inbox.reply_draft.get_untracked().trim().to_owned();
    if text.is_empty() || ui.inbox.reply_sending.get_untracked() {
        return;
    }
    if !ui.has_rpc_dispatcher() {
        cancel_inline_reply(ui);
        ui.notify("Fixture: reply sent");
        return;
    }
    let (method, params, message) = match &target {
        ReplyTarget::Card { card_id, .. } => (
            "comment.add",
            json!({ "card_id": card_id, "body": text }),
            "Reply sent",
        ),
        ReplyTarget::Terminal { terminal_id, .. } => (
            "terminal.send",
            json!({ "terminal_id": terminal_id, "text": text, "submit": true }),
            "Sent to terminal",
        ),
        ReplyTarget::GitHub {
            repository,
            kind,
            number,
            url,
            ..
        } => {
            let reference = GitHubReference {
                repository: repository.clone(),
                kind: kind.clone(),
                number: Some(*number),
                sha: None,
                url: url.clone(),
            };
            (
                "github.remote.comment",
                json!({ "reference": reference, "body": text }),
                "GitHub comment posted",
            )
        }
    };
    let generation = ui.inbox.reply_generation.get_untracked();
    ui.inbox.reply_sending.set(true);
    dispatch_complete(ui, method, params, move |res| {
        batch(|| {
            ui.inbox.reply_sending.set(false);
            if res.is_ok()
                && ui.inbox.reply_generation.get_untracked() == generation
                && ui
                    .inbox
                    .reply_target
                    .with_untracked(|active| active.as_ref() == Some(&target))
            {
                cancel_inline_reply(ui);
            }
        });
        if res.is_ok() {
            ui.notify(message);
            if let ReplyTarget::Terminal { terminal_id, .. } = target {
                set_timeout(std::time::Duration::from_millis(600), move || {
                    fetch_terminal_preview(ui, terminal_id, 16);
                });
            }
        }
    });
}

pub fn format_relative(ts_ms: u64, now_ms: u64) -> String {
    if ts_ms == 0 {
        return String::new();
    }
    let elapsed_s = now_ms.saturating_sub(ts_ms) / 1000;
    if elapsed_s < 60 {
        "Just now".into()
    } else if elapsed_s < 3600 {
        format!("{}m ago", elapsed_s / 60)
    } else if elapsed_s < 86_400 {
        format!("{}h ago", elapsed_s / 3600)
    } else {
        format!("{}d ago", elapsed_s / 86_400)
    }
}

pub fn format_clock_hm(ts_ms: u64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ts_ms as i64)
        .single()
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_default()
}

pub fn format_defer_until(ts_ms: u64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ts_ms as i64)
        .single()
        .map(|dt| dt.format("%b %d %H:%M").to_string())
        .unwrap_or_default()
}

/// Left-rail Inbox badge count: only items requiring direct action right now.
pub fn current_inbox_count(inbox: &DailyInbox) -> usize {
    inbox.actionable_count
}
