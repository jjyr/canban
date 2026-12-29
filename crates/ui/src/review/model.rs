use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RepositoryLocation {
    pub host_id: String,
    pub root: String,
}

pub const MAX_SCOPED_REVIEW_DRAFTS: usize = 64;

/// Isolation key for in-progress diff review drafts (`pending_comments`, summary, verdict, anchor).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReviewDraftScope {
    /// Standalone Git compare/client workbench scoped by host, project, and physical checkout path.
    /// An empty `cwd` denotes the Project's main directory.
    Checkout {
        host: String,
        project_id: String,
        cwd: String,
    },
    /// Card-bound review (local card worktree or Card-linked GitHub PR).
    Card {
        host: String,
        project_id: String,
        card_id: String,
    },
    /// GitHub PR opened directly from the GitHub browser without an associated Card.
    StandalonePr { repository: String, number: u64 },
}

impl ReviewDraftScope {
    pub fn is_foreign_project(&self, host: &str, project_id: &str) -> bool {
        match self {
            Self::Checkout {
                host: h,
                project_id: p,
                ..
            }
            | Self::Card {
                host: h,
                project_id: p,
                ..
            } => h != host || p != project_id,
            Self::StandalonePr { .. } => false,
        }
    }

    pub fn matches_project(&self, host: &str, project_id: &str) -> bool {
        match self {
            Self::Checkout {
                host: h,
                project_id: p,
                ..
            }
            | Self::Card {
                host: h,
                project_id: p,
                ..
            } => h == host && p == project_id,
            Self::StandalonePr { .. } => false,
        }
    }

    pub fn matches_card(&self, card_id: &str) -> bool {
        matches!(self, Self::Card { card_id: cid, .. } if cid == card_id)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DraftScopeInput<'a> {
    pub host: &'a str,
    pub project_id: &'a str,
    pub project_dir: Option<&'a str>,
    pub mode: &'a str,
    pub review_card_id: &'a str,
    pub ui_card_id: &'a str,
    pub card_host_project: Option<(&'a str, &'a str)>,
    pub checkout_cwd: &'a str,
    pub pr_repository: Option<&'a str>,
    pub pr_number: Option<u64>,
}

fn trim_checkout_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() > 1 {
        trimmed.trim_end_matches('/')
    } else {
        trimmed
    }
}

pub fn normalize_checkout_path(cwd: &str, project_dir: Option<&str>) -> String {
    let norm_cwd = trim_checkout_path(cwd);
    if norm_cwd.is_empty() {
        return String::new();
    }
    if let Some(dir) = project_dir
        .map(trim_checkout_path)
        .filter(|d| !d.is_empty())
        && norm_cwd == dir
    {
        return String::new();
    }
    norm_cwd.to_owned()
}

pub fn resolve_draft_scope(input: DraftScopeInput<'_>) -> ReviewDraftScope {
    let card_id = if !input.review_card_id.is_empty() {
        input.review_card_id
    } else if input.mode != "git" && !input.ui_card_id.is_empty() {
        input.ui_card_id
    } else {
        ""
    };
    if !card_id.is_empty() {
        let (h, p) = input
            .card_host_project
            .unwrap_or((input.host, input.project_id));
        return ReviewDraftScope::Card {
            host: h.to_owned(),
            project_id: p.to_owned(),
            card_id: card_id.to_owned(),
        };
    }
    if input.mode == "github_pr"
        && let (Some(repo), Some(num)) = (
            input.pr_repository.map(str::trim).filter(|s| !s.is_empty()),
            input.pr_number.filter(|&n| n > 0),
        )
    {
        return ReviewDraftScope::StandalonePr {
            repository: repo.to_owned(),
            number: num,
        };
    }
    ReviewDraftScope::Checkout {
        host: input.host.to_owned(),
        project_id: input.project_id.to_owned(),
        cwd: normalize_checkout_path(input.checkout_cwd, input.project_dir),
    }
}

pub fn draft_scope_from_read_context(
    read_context: &str,
    project_dir: Option<&str>,
) -> Option<ReviewDraftScope> {
    let parsed: Value = serde_json::from_str(read_context).ok()?;
    let arr = parsed.as_array()?;
    let host = arr.first()?.as_str()?;
    let project_id = arr.get(1)?.as_str()?;
    let kind = arr.get(2)?.as_str()?;
    let cwd = arr.get(3)?.as_str()?;
    if kind != "checkout" {
        return None;
    }
    Some(ReviewDraftScope::Checkout {
        host: host.to_owned(),
        project_id: project_id.to_owned(),
        cwd: normalize_checkout_path(cwd, project_dir),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewDraftSnapshot {
    pub pending_comments: Vec<PendingInlineComment>,
    pub submit_summary: String,
    pub submit_gh_event: String,
    pub draft_anchor_sha: Option<String>,
    pub draft_drift_dismissed: bool,
    pub loaded_draft_key: (String, u64),
}

impl Default for ReviewDraftSnapshot {
    fn default() -> Self {
        Self {
            pending_comments: Vec::new(),
            submit_summary: String::new(),
            submit_gh_event: "COMMENT".into(),
            draft_anchor_sha: None,
            draft_drift_dismissed: false,
            loaded_draft_key: (String::new(), 0),
        }
    }
}

impl ReviewDraftSnapshot {
    pub fn is_empty(&self) -> bool {
        self.pending_comments.is_empty()
            && self.submit_summary.trim().is_empty()
            && self.submit_gh_event == "COMMENT"
            && self.draft_anchor_sha.is_none()
            && !self.draft_drift_dismissed
            && self.loaded_draft_key.1 == 0
    }

    pub fn from_server_draft(draft: &canban_types::ReviewDraft) -> Self {
        let pending_comments = draft
            .comments
            .iter()
            .map(|c| PendingInlineComment {
                id: c.id.clone(),
                path: c.path.clone(),
                section: c.section.clone(),
                line: c.line,
                end_line: c.end_line,
                side: c.side.clone(),
                source: match c.surface {
                    canban_types::ReviewAnnotationSurface::Diff => AnnotationSource::Diff,
                    canban_types::ReviewAnnotationSurface::File => AnnotationSource::File,
                },
                hunk_header: c.hunk_header.clone(),
                snippet: c.snippet.clone(),
                body: c.body.clone(),
                origin: c.effective_origin(),
                severity: c.severity,
                status: c.status,
                author: c.author.clone(),
                reviewer_id: c.reviewer_id.clone(),
                reviewer_run_id: c.reviewer_run_id.clone(),
                anchor_sha: c.anchor_sha.clone(),
                edited_by_user: c.edited_by_user,
            })
            .collect();
        let submit_gh_event = match draft.verdict.as_str() {
            "approve" => "APPROVE",
            "request_changes" => "REQUEST_CHANGES",
            _ => "COMMENT",
        }
        .to_owned();
        let draft_ver = draft.revision.max(draft.updated_at);
        Self {
            pending_comments,
            submit_summary: draft.summary.clone(),
            submit_gh_event,
            draft_anchor_sha: draft.compare_sha.clone(),
            draft_drift_dismissed: false,
            loaded_draft_key: (draft.card_id.clone(), draft_ver),
        }
    }
}

/// Bounded per-scope storage for in-progress diff review drafts across Projects, worktrees, and Cards/PRs.
#[derive(Clone, Debug)]
pub struct ReviewDraftStore {
    entries: crate::cache::LruCache<ReviewDraftScope, ReviewDraftSnapshot>,
}

impl Default for ReviewDraftStore {
    fn default() -> Self {
        Self::new(MAX_SCOPED_REVIEW_DRAFTS)
    }
}

impl ReviewDraftStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: crate::cache::LruCache::new(capacity),
        }
    }

    pub fn save(&mut self, scope: ReviewDraftScope, snapshot: ReviewDraftSnapshot) {
        if snapshot.is_empty() {
            self.entries.retain(|k, _| k != &scope);
        } else {
            self.entries.insert(scope, snapshot);
        }
    }

    pub fn load(&mut self, scope: &ReviewDraftScope) -> ReviewDraftSnapshot {
        self.entries.get(scope).cloned().unwrap_or_default()
    }

    pub fn peek(&self, scope: &ReviewDraftScope) -> Option<&ReviewDraftSnapshot> {
        self.entries.peek(scope)
    }

    pub fn pending_count(&self, scope: &ReviewDraftScope) -> usize {
        self.entries
            .peek(scope)
            .map_or(0, |d| d.pending_comments.len())
    }

    pub fn clear_scope(&mut self, scope: &ReviewDraftScope) {
        self.entries.retain(|k, _| k != scope);
    }

    pub fn clear_card(&mut self, card_id: &str) {
        self.entries.retain(|k, _| !k.matches_card(card_id));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HydrateAction {
    Unchanged,
    Apply(ReviewDraftSnapshot),
    ClearAnchorOnly,
}

pub fn plan_server_draft_hydration(
    active_scope: Option<&ReviewDraftScope>,
    current_loaded_key: &(String, u64),
    card_id: &str,
    server_draft: Option<&canban_types::ReviewDraft>,
    force: bool,
) -> HydrateAction {
    if let Some(draft) = server_draft {
        let key = (card_id.to_owned(), draft.revision.max(draft.updated_at));
        if !force && current_loaded_key == &key {
            return HydrateAction::Unchanged;
        }
        return HydrateAction::Apply(ReviewDraftSnapshot::from_server_draft(draft));
    }
    let server_draft_removed = current_loaded_key.0 == card_id && current_loaded_key.1 > 0;
    let foreign_scope = active_scope.is_some_and(|s| !s.matches_card(card_id));
    let foreign_loaded = !current_loaded_key.0.is_empty() && current_loaded_key.0 != card_id;
    if force || server_draft_removed {
        if server_draft_removed || foreign_scope || foreign_loaded {
            HydrateAction::Apply(ReviewDraftSnapshot {
                loaded_draft_key: (card_id.to_owned(), 0),
                ..Default::default()
            })
        } else {
            HydrateAction::ClearAnchorOnly
        }
    } else {
        HydrateAction::Unchanged
    }
}

/// Switches the active draft scope, saving any prior scope's draft and loading the target scope's
/// saved bucket. Returns `true` when an actual switch between two distinct scopes occurred.
pub fn switch_draft_scope_pure(
    active_scope: &mut Option<ReviewDraftScope>,
    current: &mut ReviewDraftSnapshot,
    store: &mut ReviewDraftStore,
    inferred_prev: Option<ReviewDraftScope>,
    next: ReviewDraftScope,
) -> bool {
    if active_scope.as_ref() == Some(&next) {
        return false;
    }
    let prev = active_scope
        .take()
        .or_else(|| inferred_prev.filter(|s| s != &next));
    if let Some(old) = prev {
        store.save(old, std::mem::take(current));
        *current = store.load(&next);
        *active_scope = Some(next);
        true
    } else {
        if current.is_empty() {
            *current = store.load(&next);
        }
        *active_scope = Some(next);
        false
    }
}

pub fn rail_pending_count_pure(
    active_scope: Option<&ReviewDraftScope>,
    active_pending_len: usize,
    store: &ReviewDraftStore,
    current_host: &str,
    current_project_id: &str,
    current_page: &str,
) -> usize {
    if let Some(scope) = active_scope {
        let matches_active = match scope {
            ReviewDraftScope::Checkout { .. } | ReviewDraftScope::Card { .. } => {
                scope.matches_project(current_host, current_project_id)
            }
            ReviewDraftScope::StandalonePr { .. } => current_page == "review",
        };
        if matches_active {
            active_pending_len
        } else {
            store.pending_count(&ReviewDraftScope::Checkout {
                host: current_host.to_owned(),
                project_id: current_project_id.to_owned(),
                cwd: String::new(),
            })
        }
    } else {
        active_pending_len
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnnotationSource {
    #[default]
    Diff,
    File,
}

impl AnnotationSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Diff => "Diff",
            Self::File => "File",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingInlineComment {
    pub id: String,
    pub path: String,
    pub section: String,
    pub line: u64,
    pub end_line: Option<u64>,
    pub side: String, // "LEFT" | "RIGHT"
    pub source: AnnotationSource,
    pub hunk_header: Option<String>,
    pub snippet: String,
    pub body: String,
    pub origin: canban_types::ReviewCommentOrigin,
    pub severity: Option<canban_types::ReviewSeverity>,
    pub status: canban_types::ReviewCommentStatus,
    pub author: Option<String>,
    pub reviewer_id: Option<String>,
    pub reviewer_run_id: Option<String>,
    pub anchor_sha: Option<String>,
    pub edited_by_user: bool,
}

impl PendingInlineComment {
    pub fn is_included(&self) -> bool {
        self.status.is_included()
    }

    pub fn is_blocker(&self) -> bool {
        self.is_included() && self.severity == Some(canban_types::ReviewSeverity::Blocker)
    }

    pub fn to_server_json(&self) -> Value {
        let surface = match self.source {
            AnnotationSource::Diff => "diff",
            AnnotationSource::File => "file",
        };
        let origin = match self.origin {
            canban_types::ReviewCommentOrigin::Human => "human",
            canban_types::ReviewCommentOrigin::Reviewer => "reviewer",
        };
        let status = match self.status {
            canban_types::ReviewCommentStatus::Active => "active",
            canban_types::ReviewCommentStatus::Accepted => "accepted",
            canban_types::ReviewCommentStatus::Dismissed => "dismissed",
        };
        let severity = self.severity.map(|s| match s {
            canban_types::ReviewSeverity::Blocker => "blocker",
            canban_types::ReviewSeverity::Nit => "nit",
        });
        json!({
            "id": self.id,
            "path": self.path,
            "section": self.section,
            "line": self.line,
            "end_line": self.end_line,
            "side": self.side,
            "surface": surface,
            "hunk_header": self.hunk_header,
            "snippet": self.snippet,
            "body": self.body,
            "origin": origin,
            "severity": severity,
            "status": status,
            "author": self.author,
            "reviewer_id": self.reviewer_id,
            "reviewer_run_id": self.reviewer_run_id,
            "anchor_sha": self.anchor_sha,
            "edited_by_user": self.edited_by_user,
        })
    }
    pub fn normalized_range(&self) -> Option<(u64, u64)> {
        if self.line == 0 {
            return None;
        }
        let end = self.end_line.unwrap_or(self.line).max(self.line);
        Some((self.line, end))
    }

    pub fn anchor_line(&self) -> u64 {
        self.normalized_range().map_or(0, |(_, end)| end)
    }

    pub fn location_display(&self) -> String {
        match self.normalized_range() {
            None => self.path.clone(),
            Some((start, end)) if start == end => format!("{}:L{start}", self.path),
            Some((start, end)) => format!("{}:L{start}-L{end}", self.path),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineTarget {
    pub path: String,
    pub section: String,
    pub line: u64,
    pub end_line: Option<u64>,
    pub side: String,
    pub source: AnnotationSource,
    pub snippet: String,
    pub editing_author: Option<String>,
    pub editing_id: Option<String>,
}

impl LineTarget {
    pub fn normalized_range(&self) -> Option<(u64, u64)> {
        if self.line == 0 {
            return None;
        }
        let end = self.end_line.unwrap_or(self.line).max(self.line);
        Some((self.line, end))
    }

    pub fn anchor_line(&self) -> u64 {
        self.normalized_range().map_or(0, |(_, end)| end)
    }

    pub fn location_display(&self) -> String {
        match self.normalized_range() {
            None => format!("{} (file)", self.path),
            Some((start, end)) if start == end => format!("{}:L{start}", self.path),
            Some((start, end)) => format!("{}:L{start}-L{end}", self.path),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GapExpansion {
    pub from_top: u64,
    pub from_bottom: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnchorEdge {
    HunkStart,
    HunkEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullRefreshTarget {
    Commits,
    Files,
    Diff,
}

#[derive(Clone, Copy)]
pub(crate) struct PullRefreshSlot {
    refreshing: Signal<bool>,
    hold_ready: Signal<bool>,
    ticket: Signal<u64>,
}

impl PullRefreshSlot {
    fn new() -> Self {
        Self {
            refreshing: signal(false),
            hold_ready: signal(false),
            ticket: signal(0),
        }
    }

    pub(crate) fn is_refreshing(self) -> bool {
        self.refreshing.get()
    }

    pub(crate) fn is_refreshing_untracked(self) -> bool {
        self.refreshing.get_untracked()
    }

    /// Starts a new pull-to-refresh cycle: advances the cancellation ticket,
    /// clears `hold_ready`, and marks the slot `refreshing`. Returns the new ticket.
    pub(crate) fn begin(self) -> u64 {
        let next = self.ticket.get_untracked() + 1;
        self.ticket.set(next);
        self.hold_ready.set(false);
        self.refreshing.set(true);
        next
    }

    /// Arms `hold_ready` if `ticket` is still current. Returns `true` when armed.
    pub(crate) fn mark_hold_ready(self, ticket: u64) -> bool {
        if self.ticket.try_get() == Some(ticket) {
            self.hold_ready.set(true);
            true
        } else {
            false
        }
    }

    /// Clears `refreshing` for an offline/no-op bounce if `ticket` is still current.
    pub(crate) fn cancel_if_current(self, ticket: u64) {
        if self.ticket.try_get() == Some(ticket) {
            self.refreshing.set(false);
        }
    }

    /// Ends the refresh spinner when both active and past the minimum hold window.
    pub(crate) fn finish_if_ready(self) {
        if self.refreshing.get_untracked() && self.hold_ready.get_untracked() {
            self.refreshing.set(false);
        }
    }

    /// Invalidates any in-flight hold timer and immediately stops refreshing.
    pub(crate) fn reset(self) {
        self.ticket.update(|n| *n += 1);
        self.hold_ready.set(false);
        self.refreshing.set(false);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PullRefreshSlots {
    slots: [PullRefreshSlot; 3],
}

impl PullRefreshSlots {
    pub(crate) fn new() -> Self {
        Self {
            slots: [
                PullRefreshSlot::new(),
                PullRefreshSlot::new(),
                PullRefreshSlot::new(),
            ],
        }
    }

    const fn index(target: PullRefreshTarget) -> usize {
        match target {
            PullRefreshTarget::Commits => 0,
            PullRefreshTarget::Files => 1,
            PullRefreshTarget::Diff => 2,
        }
    }

    pub(crate) fn slot(self, target: PullRefreshTarget) -> PullRefreshSlot {
        self.slots[Self::index(target)]
    }

    pub(crate) fn is_refreshing(self, target: PullRefreshTarget) -> bool {
        self.slot(target).is_refreshing()
    }

    pub(crate) fn is_refreshing_untracked(self, target: PullRefreshTarget) -> bool {
        self.slot(target).is_refreshing_untracked()
    }

    pub(crate) fn finish_ready(self) {
        for slot in self.slots {
            slot.finish_if_ready();
        }
    }

    pub(crate) fn reset_all(self) {
        for slot in self.slots {
            slot.reset();
        }
    }
}

/// Mutually-exclusive inline action state for a remote GitHub PR comment.
/// Enforces at compile time that editing and deleting cannot be active simultaneously
/// and that drafts/errors cannot outlive their active comment action.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum RemoteCommentAction {
    #[default]
    Idle,
    Editing {
        id: u64,
        draft: String,
        error: String,
    },
    Deleting {
        id: u64,
        error: String,
    },
}

impl RemoteCommentAction {
    pub(crate) fn editing_id(&self) -> Option<u64> {
        match self {
            Self::Editing { id, .. } => Some(*id),
            Self::Idle | Self::Deleting { .. } => None,
        }
    }

    pub(crate) fn deleting_id(&self) -> Option<u64> {
        match self {
            Self::Deleting { id, .. } => Some(*id),
            Self::Idle | Self::Editing { .. } => None,
        }
    }

    pub(crate) fn edit_draft(&self) -> &str {
        match self {
            Self::Editing { draft, .. } => draft.as_str(),
            Self::Idle | Self::Deleting { .. } => "",
        }
    }

    pub(crate) fn edit_error(&self) -> &str {
        match self {
            Self::Editing { error, .. } => error.as_str(),
            Self::Idle | Self::Deleting { .. } => "",
        }
    }

    pub(crate) fn delete_error(&self) -> &str {
        match self {
            Self::Deleting { error, .. } => error.as_str(),
            Self::Idle | Self::Editing { .. } => "",
        }
    }

    pub(crate) fn set_edit_draft(&mut self, next: String) {
        if let Self::Editing { draft, .. } = self {
            *draft = next;
        }
    }

    pub(crate) fn set_edit_error(&mut self, next: String) {
        if let Self::Editing { error, .. } = self {
            *error = next;
        }
    }

    pub(crate) fn set_delete_error(&mut self, next: String) {
        if let Self::Deleting { error, .. } = self {
            *error = next;
        }
    }
}

#[derive(Clone, Copy)]
pub struct DiffViewport {
    pub scroll: ElementRef,
    pub content: ElementRef,
    pub bottom_space: Signal<f32>,
}

#[derive(Clone, Copy)]
pub struct State {
    pub compact: Signal<bool>,
    pub sidebar_open: Signal<bool>,
    pub compare_open: Signal<bool>,
    pub collapsed_files: Signal<std::collections::BTreeSet<String>>,
    pub auto_collapsed_seen: Stored<std::collections::BTreeSet<String>>,
    pub viewport: Stored<Option<DiffViewport>>,
    pub file_targets: Stored<std::collections::BTreeMap<String, ElementRef>>,
    pub card_drawer_open: Signal<bool>,
    pub commits_open: Signal<bool>,
    pub compact_commits_open: Signal<bool>,
    pub compact_wide: Signal<bool>,
    /// "git" (ad-hoc Git comparison), "card_local" (Card worktree/branch), or "github_pr" (remote PR)
    pub mode: Signal<String>,
    pub review_card_id: Signal<String>,
    pub base_ref: Signal<String>,
    pub compare_ref: Signal<String>,
    pub three_dot: Signal<bool>,
    /// Optional GitHub PR target (`{ "repository": "owner/repo", "number": 42 }`)
    pub pr_target: Signal<Option<Value>>,
    pub selected_file: Signal<String>,
    pub summary_revision: Signal<u64>,
    pub pending_file: Stored<String>,
    pub read_cache: Stored<Arc<super::cache::ReadCache>>,
    pub read_context: Stored<String>,
    pub refs_request: Stored<String>,
    pub log_request: Stored<String>,
    pub compare_request: Stored<String>,
    pub prepared_lines: Signal<Arc<super::cache::PreparedLines>>,
    pub prepared_hunks: Signal<Arc<super::cache::PreparedHunks>>,
    pub visible_file_limit: Signal<usize>,
    pub refs_data: Signal<Value>,
    pub compare_data: Signal<Value>,
    pub(super) pending_stage: Signal<Option<(String, Vec<String>, bool)>>,
    pub(super) pending_unstage: Signal<Option<(String, Vec<String>, bool)>>,
    pub refs_loading: Signal<bool>,
    pub compare_loading: Signal<bool>,
    pub refresh_pending: Signal<bool>,
    pub error: Signal<String>,
    pub refs_ticket: Signal<u64>,
    pub compare_ticket: Signal<u64>,
    pub pending_comments: Signal<Vec<PendingInlineComment>>,
    pub active_line: Signal<Option<LineTarget>>,
    pub line_draft: Signal<String>,
    pub(crate) remote_comment_action: Signal<RemoteCommentAction>,
    pub submit_open: Signal<bool>,
    pub submit_summary: Signal<String>,
    pub(crate) submit_action: Signal<String>,
    pub(crate) submit_profile: Signal<String>,
    pub submit_gh_event: Signal<String>,
    pub(crate) submit_move_develop: Signal<bool>,
    pub(crate) submit_create_worktree: Signal<bool>,
    pub(crate) submit_new_card_title: Signal<String>,
    pub(crate) delivery_customize: Signal<bool>,
    pub(crate) delivery_mode: Signal<String>,
    pub(crate) delivery_strategy: Signal<String>,
    /// Active checkout path override for Git client operations (empty = Project main directory).
    pub checkout_cwd: Signal<String>,
    pub repository: Signal<Option<RepositoryLocation>>,
    pub repository_picker: Signal<bool>,
    /// Selected branch or ref in the left sidebar `Commits` explorer.
    pub log_branch: Signal<String>,
    pub log_query: Signal<String>,
    pub log_commits: Signal<Vec<Value>>,
    pub log_has_more: Signal<bool>,
    pub log_loading: Signal<bool>,
    pub(crate) pull_refresh: PullRefreshSlots,
    pub log_ticket: Signal<u64>,
    /// Saved `(mode, base_ref, compare_ref)` when drilling into a commit from `Commits in range`.
    pub range_backup: Signal<Option<(String, String, String)>>,
    pub commit_summary: Signal<String>,
    pub commit_description: Signal<String>,
    pub commit_amend: Signal<bool>,
    pub discard_confirm: Signal<Option<Vec<String>>>,
    pub active_draft_scope: Signal<Option<ReviewDraftScope>>,
    pub draft_store: Stored<ReviewDraftStore>,
    pub draft_store_revision: Signal<u64>,
    pub loaded_draft_key: Stored<(String, u64)>,
    pub draft_anchor_sha: Signal<Option<String>>,
    pub draft_drift_dismissed: Signal<bool>,
    pub expanded_gaps: Signal<std::collections::BTreeMap<(String, usize), GapExpansion>>,
    pub file_lines_cache: Stored<super::cache::FileLinesCache>,
    pub file_lines_loading: Signal<std::collections::BTreeSet<String>>,
    pub file_lines_errors: Signal<std::collections::BTreeMap<String, String>>,
    pub file_lines_revision: Signal<u64>,
    pub anchor_targets: Stored<std::collections::BTreeMap<(String, usize, AnchorEdge), ElementRef>>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> Self {
        Self {
            compact: signal(false),
            sidebar_open: signal(true),
            compare_open: signal(false),
            collapsed_files: signal(Default::default()),
            auto_collapsed_seen: stored(Default::default()),
            viewport: stored(None),
            file_targets: stored(Default::default()),
            card_drawer_open: signal(false),
            commits_open: signal(false),
            compact_commits_open: signal(false),
            compact_wide: signal(false),
            mode: signal("git".into()),
            review_card_id: signal(String::new()),
            base_ref: signal(String::new()),
            compare_ref: signal(String::new()),
            three_dot: signal(true),
            pr_target: signal(None),
            selected_file: signal(String::new()),
            summary_revision: signal(0),
            pending_file: stored(String::new()),
            read_cache: stored(Arc::new(super::cache::ReadCache::default())),
            read_context: stored(String::new()),
            refs_request: stored(String::new()),
            log_request: stored(String::new()),
            compare_request: stored(String::new()),
            prepared_lines: signal(Arc::default()),
            prepared_hunks: signal(Arc::default()),
            visible_file_limit: signal(4),
            refs_data: signal(json!({})),
            pending_stage: signal(None),
            pending_unstage: signal(None),
            compare_data: signal(json!({})),
            refs_loading: signal(false),
            compare_loading: signal(false),
            refresh_pending: signal(false),
            error: signal(String::new()),
            refs_ticket: signal(0),
            compare_ticket: signal(0),
            pending_comments: signal(Vec::new()),
            active_line: signal(None),
            line_draft: signal(String::new()),
            remote_comment_action: signal(RemoteCommentAction::Idle),
            submit_open: signal(false),
            submit_summary: signal(String::new()),
            submit_action: signal("terminal".into()),
            submit_profile: signal(String::new()),
            submit_gh_event: signal("COMMENT".into()),
            submit_move_develop: signal(true),
            submit_create_worktree: signal(false),
            submit_new_card_title: signal(String::new()),
            delivery_customize: signal(false),
            delivery_mode: signal("local".into()),
            delivery_strategy: signal("rebase".into()),
            checkout_cwd: signal(String::new()),
            repository: signal(None),
            repository_picker: signal(false),
            log_branch: signal(String::new()),
            log_query: signal(String::new()),
            log_commits: signal(Vec::new()),
            log_has_more: signal(false),
            log_loading: signal(false),
            pull_refresh: PullRefreshSlots::new(),
            log_ticket: signal(0),
            range_backup: signal(None),
            commit_summary: signal(String::new()),
            commit_description: signal(String::new()),
            commit_amend: signal(false),
            discard_confirm: signal(None),
            active_draft_scope: signal(None),
            draft_store: stored(ReviewDraftStore::default()),
            draft_store_revision: signal(0),
            loaded_draft_key: stored((String::new(), 0)),
            draft_anchor_sha: signal(None),
            draft_drift_dismissed: signal(false),
            expanded_gaps: signal(Default::default()),
            file_lines_cache: stored(super::cache::FileLinesCache::default()),
            file_lines_loading: signal(Default::default()),
            file_lines_errors: signal(Default::default()),
            file_lines_revision: signal(0),
            anchor_targets: stored(Default::default()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: char, // '@', '+', '-', ' ', '\\'
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: u64,
    pub old_count: u64,
    pub new_start: u64,
    pub new_count: u64,
    pub context: String,
    pub lines: Vec<DiffLine>,
}

impl DiffHunk {
    pub fn entry_old(&self) -> u64 {
        if self.old_count > 0 {
            self.old_start
        } else {
            self.old_start + 1
        }
    }

    pub fn entry_new(&self) -> u64 {
        if self.new_count > 0 {
            self.new_start
        } else {
            self.new_start + 1
        }
    }

    pub fn exit_old(&self) -> u64 {
        if self.old_count > 0 {
            self.old_start + self.old_count
        } else {
            self.old_start + 1
        }
    }

    pub fn exit_new(&self) -> u64 {
        if self.new_count > 0 {
            self.new_start + self.new_count
        } else {
            self.new_start + 1
        }
    }

    pub fn ends_with_no_newline(&self) -> bool {
        self.lines.last().is_some_and(|l| l.kind == '\\')
    }

    pub fn formatted_header(&self, expanded_above: u64) -> String {
        if expanded_above == 0 {
            return self.header.clone();
        }
        let adj_old_start = self.entry_old().saturating_sub(expanded_above);
        let adj_old_count = self.old_count + expanded_above;
        let adj_new_start = self.entry_new().saturating_sub(expanded_above);
        let adj_new_count = self.new_count + expanded_above;
        if self.context.is_empty() {
            format!("@@ -{adj_old_start},{adj_old_count} +{adj_new_start},{adj_new_count} @@")
        } else {
            format!(
                "@@ -{adj_old_start},{adj_old_count} +{adj_new_start},{adj_new_count} @@ {}",
                self.context
            )
        }
    }
}

fn parse_hunk_range(spec: &str) -> (u64, u64) {
    if let Some((start, count)) = spec.split_once(',') {
        (start.parse().unwrap_or(1), count.parse().unwrap_or(1))
    } else {
        (spec.parse().unwrap_or(1), 1)
    }
}

fn parse_hunk_header(raw: &str) -> Option<(u64, u64, u64, u64, String)> {
    let after = raw.strip_prefix("@@")?;
    let (header, context) = after.split_once("@@")?;
    let mut old_start = 1u64;
    let mut old_count = 1u64;
    let mut new_start = 1u64;
    let mut new_count = 1u64;
    for part in header.split_whitespace() {
        if let Some(old_spec) = part.strip_prefix('-') {
            (old_start, old_count) = parse_hunk_range(old_spec);
        } else if let Some(new_spec) = part.strip_prefix('+') {
            (new_start, new_count) = parse_hunk_range(new_spec);
        }
    }
    Some((
        old_start,
        old_count,
        new_start,
        new_count,
        context.trim().to_owned(),
    ))
}

fn is_diff_metadata_line(raw: &str) -> bool {
    raw.starts_with("diff --git ")
        || raw.starts_with("index ")
        || raw.starts_with("--- ")
        || raw.starts_with("+++ ")
        || raw.starts_with("new file mode ")
        || raw.starts_with("deleted file mode ")
        || raw.starts_with("similarity index ")
        || raw.starts_with("rename from ")
        || raw.starts_with("rename to ")
        || raw.starts_with("old mode ")
        || raw.starts_with("new mode ")
}

pub fn parse_unified_hunks(patch: &str) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut current: Option<DiffHunk> = None;
    let mut old_ln = 0u64;
    let mut new_ln = 0u64;

    for raw in patch.lines() {
        if is_diff_metadata_line(raw) {
            continue;
        }
        if let Some((os, oc, ns, nc, ctx)) = parse_hunk_header(raw) {
            if let Some(prev) = current.take() {
                hunks.push(prev);
            }
            old_ln = os;
            new_ln = ns;
            current = Some(DiffHunk {
                header: raw.to_owned(),
                old_start: os,
                old_count: oc,
                new_start: ns,
                new_count: nc,
                context: ctx,
                lines: Vec::new(),
            });
            continue;
        }
        let Some(hunk) = current.as_mut() else {
            continue;
        };
        if raw.starts_with('\\') {
            hunk.lines.push(DiffLine {
                kind: '\\',
                old_line: None,
                new_line: None,
                text: raw.to_owned(),
            });
        } else if let Some(added) = raw.strip_prefix('+') {
            let ln = new_ln.max(1);
            hunk.lines.push(DiffLine {
                kind: '+',
                old_line: None,
                new_line: Some(ln),
                text: added.to_owned(),
            });
            new_ln = ln + 1;
        } else if let Some(removed) = raw.strip_prefix('-') {
            let ln = old_ln.max(1);
            hunk.lines.push(DiffLine {
                kind: '-',
                old_line: Some(ln),
                new_line: None,
                text: removed.to_owned(),
            });
            old_ln = ln + 1;
        } else {
            let content = raw.strip_prefix(' ').unwrap_or(raw);
            let o = old_ln.max(1);
            let n = new_ln.max(1);
            hunk.lines.push(DiffLine {
                kind: ' ',
                old_line: Some(o),
                new_line: Some(n),
                text: content.to_owned(),
            });
            old_ln = o + 1;
            new_ln = n + 1;
        }
    }
    if let Some(prev) = current.take() {
        hunks.push(prev);
    }
    hunks
}

pub fn parse_unified_hunk_lines(patch: &str) -> Vec<DiffLine> {
    let mut out = Vec::new();
    for hunk in parse_unified_hunks(patch) {
        out.push(DiffLine {
            kind: '@',
            old_line: None,
            new_line: None,
            text: hunk.header,
        });
        out.extend(hunk.lines);
    }
    out
}

fn append_formatted_annotation(out: &mut String, idx: usize, item: &PendingInlineComment) {
    let location = item.location_display();
    let file_note = if item.line == 0 { " (file)" } else { "" };
    let side_note = if item.source == AnnotationSource::Diff && item.side == "LEFT" {
        " (old)"
    } else {
        ""
    };
    let source_note = if item.section.is_empty() {
        String::new()
    } else {
        format!(" ({})", item.section)
    };
    out.push_str(&format!(
        "\n{}. **`{location}`**{file_note}{side_note}{source_note}\n",
        idx + 1,
    ));
    let snippet = item.snippet.trim_matches('\n');
    if !snippet.trim().is_empty() {
        if snippet.contains('\n') {
            let fence = if snippet.contains("```") {
                "````"
            } else {
                "```"
            };
            out.push_str(&format!("   {fence}\n"));
            for sline in snippet.lines() {
                out.push_str(&format!("   {sline}\n"));
            }
            out.push_str(&format!("   {fence}\n"));
        } else {
            let trimmed = snippet.trim();
            if trimmed.contains('`') {
                out.push_str(&format!("   > `` {trimmed} ``\n"));
            } else {
                out.push_str(&format!("   > `{trimmed}`\n"));
            }
        }
    }
    if !item.body.trim().is_empty() {
        for line in item.body.trim().lines() {
            out.push_str(&format!("   {line}\n"));
        }
    }
}

/// Formats unified Diff + Files annotations into clean Agent-ready Markdown, excluding dismissed findings.
pub fn format_agent_annotations(
    context_label: &str,
    summary: &str,
    comments: &[PendingInlineComment],
) -> String {
    let included: Vec<&PendingInlineComment> =
        comments.iter().filter(|c| c.is_included()).collect();
    if included.is_empty() && summary.trim().is_empty() {
        return String::new();
    }
    let ctx = context_label.trim();
    let mut out = if ctx.is_empty() {
        "### Review Notes\n".to_owned()
    } else {
        format!("### Review Notes ({ctx})\n")
    };
    if !summary.trim().is_empty() {
        out.push('\n');
        out.push_str(summary.trim());
        out.push('\n');
    }
    for (idx, item) in included.iter().enumerate() {
        append_formatted_annotation(&mut out, idx, item);
    }
    out
}

pub fn format_pending_markdown(
    context_label: &str,
    summary: &str,
    comments: &[PendingInlineComment],
) -> String {
    let included: Vec<&PendingInlineComment> =
        comments.iter().filter(|c| c.is_included()).collect();
    let mut out = format!("### Code Review ({context_label})\n");
    if !summary.trim().is_empty() {
        out.push('\n');
        out.push_str(summary.trim());
        out.push('\n');
    }
    if !included.is_empty() {
        out.push_str("\n#### Inline Comments\n");
        for (idx, item) in included.iter().enumerate() {
            append_formatted_annotation(&mut out, idx, item);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConversationTargetGroup {
    Current,
    Project,
    Bots,
}

impl ConversationTargetGroup {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Current => "Current",
            Self::Project => "Project Conversations",
            Self::Bots => "Bots",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationTarget {
    pub thread_id: String,
    pub label: String,
    pub detail: Option<String>,
    pub host_id: String,
    pub group: ConversationTargetGroup,
    pub rank: u8,
    pub is_main_bot: bool,
    pub last_message_at: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ConversationRankInput<'a> {
    pub focused_on_chats: bool,
    pub focused_thread_id: Option<&'a str>,
    pub active_host_id: &'a str,
    pub active_project_id: Option<&'a str>,
    pub active_checkout_cwd: Option<&'a str>,
    pub active_card_id: Option<&'a str>,
}

/// Validates whether sending to `thread_id` is currently allowed (online host, enabled bot, non-archived).
pub fn thread_send_guard_error(
    snapshot: &canban_types::Snapshot,
    hosts: &[canban_types::HostSummary],
    thread_id: &str,
) -> Option<String> {
    let tid = thread_id.trim();
    if tid.is_empty() {
        return Some("No target conversation selected".into());
    }
    if let Some(summary) = snapshot.chat_threads.iter().find(|t| t.id == tid) {
        if summary.archived {
            return Some("Conversation is archived".into());
        }
        if summary.external_channel.is_some() {
            return Some("External channel conversations cannot receive review notes".into());
        }
    }
    let host_id = canban_types::split_qualified_host_id(tid)
        .map(|(h, _)| h)
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| snapshot.host_of(tid));
    let effective_host = if host_id.is_empty() { "local" } else { host_id };
    if crate::chats::state::is_host_offline(snapshot, hosts, effective_host) {
        let display = hosts
            .iter()
            .find(|h| h.id == effective_host)
            .map(|h| h.name.trim())
            .filter(|n| !n.is_empty())
            .or_else(|| {
                snapshot
                    .client
                    .summary_for_host(effective_host)
                    .map(|h| h.name.trim())
                    .filter(|n| !n.is_empty())
            })
            .unwrap_or(effective_host);
        return Some(format!("Host '{display}' is currently offline"));
    }
    if let Some(bot) = crate::chats::state::bot_for_thread(snapshot, tid)
        && !bot.enabled
    {
        return Some(format!(
            "Bot '{}' is disabled",
            crate::chats::state::bot_display_name(&bot)
        ));
    }
    None
}

fn describe_thread_label(
    snapshot: &canban_types::Snapshot,
    thread_id: &str,
) -> (String, Option<String>, bool, u64) {
    if let Some(card) = crate::chats::state::card_for_thread(snapshot, thread_id) {
        let last_at = snapshot
            .chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .map_or(card.created_at, |t| t.last_message_at.max(t.created_at));
        let title = card.title.trim();
        let label = if title.is_empty() {
            format!("#{}", card.number)
        } else {
            format!("#{} {title}", card.number)
        };
        return (label, Some("Task".into()), false, last_at);
    }
    if let Some(summary) = snapshot.chat_threads.iter().find(|t| t.id == thread_id) {
        let last_at = summary.last_message_at.max(summary.created_at);
        if matches!(summary.owner, canban_types::ThreadOwner::Bot { .. })
            || crate::chats::state::is_main_thread_id(&summary.id)
        {
            if let Some(bot) = crate::chats::state::bot_for_thread(snapshot, &summary.id) {
                let is_main = crate::chats::state::is_main_bot(&bot);
                return (
                    crate::chats::state::bot_display_name(&bot),
                    Some(if is_main { "Main Bot" } else { "Bot" }.into()),
                    is_main,
                    last_at,
                );
            }
            let title = summary.title.trim();
            let is_main = crate::chats::state::is_main_thread_id(&summary.id);
            return (
                if title.is_empty() {
                    if is_main { "Main Bot" } else { "Bot" }.to_owned()
                } else {
                    title.to_owned()
                },
                Some(if is_main { "Main Bot" } else { "Bot" }.into()),
                is_main,
                last_at,
            );
        }
        let title = summary.title.trim();
        let label = if title.is_empty() {
            "Conversation".to_owned()
        } else {
            title.to_owned()
        };
        return (label, None, false, last_at);
    }
    if let Some(bot) = crate::chats::state::bot_for_thread(snapshot, thread_id) {
        let is_main = crate::chats::state::is_main_bot(&bot);
        return (
            crate::chats::state::bot_display_name(&bot),
            Some(if is_main { "Main Bot" } else { "Bot" }.into()),
            is_main,
            0,
        );
    }
    (thread_id.to_owned(), None, false, 0)
}

fn thread_host_id(snapshot: &canban_types::Snapshot, thread_id: &str) -> String {
    let raw = canban_types::split_qualified_host_id(thread_id)
        .map(|(h, _)| h)
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| snapshot.host_of(thread_id));
    if raw.is_empty() {
        "local".to_owned()
    } else {
        raw.to_owned()
    }
}

fn is_valid_known_thread(snapshot: &canban_types::Snapshot, thread_id: &str) -> bool {
    snapshot
        .chat_threads
        .iter()
        .any(|t| t.id == thread_id && !t.archived && t.external_channel.is_none())
        || crate::chats::state::card_for_thread(snapshot, thread_id).is_some()
        || crate::chats::state::bot_for_thread(snapshot, thread_id).is_some()
}

/// Deterministic smart-default conversation ranking for direct annotation sending:
/// 1. Currently selected conversation in the focused pane (if on `chats` page and sendable).
/// 2. Task conversation linked to the active checkout's Card / worktree.
/// 3. Most recent active conversations in the active project.
/// 4. Main Bot (followed by enabled custom bots on the target host).
pub fn rank_conversation_targets(
    snapshot: &canban_types::Snapshot,
    hosts: &[canban_types::HostSummary],
    input: &ConversationRankInput<'_>,
) -> Vec<ConversationTarget> {
    let mut results: Vec<ConversationTarget> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    let target_host = {
        let h = input.active_host_id.trim();
        if h.is_empty() {
            crate::chats::state::operating_host_id(hosts, snapshot)
        } else {
            h.to_owned()
        }
    };

    // Tier 1: Currently selected conversation in the focused pane if on `chats` page & sendable.
    if input.focused_on_chats
        && let Some(tid) = input
            .focused_thread_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && is_valid_known_thread(snapshot, tid)
        && thread_send_guard_error(snapshot, hosts, tid).is_none()
        && seen.insert(tid.to_owned())
    {
        let (label, detail, is_main_bot, last_message_at) = describe_thread_label(snapshot, tid);
        results.push(ConversationTarget {
            thread_id: tid.to_owned(),
            label,
            detail,
            host_id: thread_host_id(snapshot, tid),
            group: ConversationTargetGroup::Current,
            rank: 1,
            is_main_bot,
            last_message_at,
        });
    }

    // Tier 2: Task conversation linked to the active checkout's Card / worktree.
    let active_card = input
        .active_card_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .and_then(|cid| {
            snapshot
                .cards
                .iter()
                .find(|c| c.id == cid && c.removed_at.is_none())
        })
        .or_else(|| {
            let norm_cwd = input
                .active_checkout_cwd
                .map(trim_checkout_path)
                .filter(|c| !c.is_empty())?;
            snapshot.cards.iter().find(|c| {
                if c.removed_at.is_none()
                    && input
                        .active_project_id
                        .is_none_or(|pid| pid.is_empty() || c.project_id == pid)
                    && snapshot.card_host(&c.id) == target_host
                {
                    let wt = c
                        .worktree
                        .as_deref()
                        .or_else(|| c.workspace.as_ref().map(|w| w.path.as_str()))
                        .map(trim_checkout_path)
                        .unwrap_or("");
                    !wt.is_empty() && wt == norm_cwd
                } else {
                    false
                }
            })
        });
    if let Some(card) = active_card {
        let tid = crate::chats::state::resolve_card_thread_id(snapshot, &card.id);
        if thread_send_guard_error(snapshot, hosts, &tid).is_none() && seen.insert(tid.clone()) {
            let (label, detail, is_main_bot, last_message_at) =
                describe_thread_label(snapshot, &tid);
            results.push(ConversationTarget {
                thread_id: tid.clone(),
                label,
                detail,
                host_id: thread_host_id(snapshot, &tid),
                group: ConversationTargetGroup::Project,
                rank: 2,
                is_main_bot,
                last_message_at,
            });
        }
    }

    // Tier 3: Most recent active conversations in the active project.
    if let Some(pid) = input
        .active_project_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut proj_candidates: Vec<ConversationTarget> = Vec::new();
        for t in &snapshot.chat_threads {
            if t.archived || t.external_channel.is_some() {
                continue;
            }
            let belongs_to_project = if t.owner.is_conversation() {
                crate::chats::state::conversation_project_id(t).as_deref() == Some(pid)
            } else if let Some(card) = crate::chats::state::card_for_thread(snapshot, &t.id) {
                card.project_id == pid && card.archived_at.is_none()
            } else {
                false
            };
            if !belongs_to_project {
                continue;
            }
            if seen.contains(&t.id) || thread_send_guard_error(snapshot, hosts, &t.id).is_some() {
                continue;
            }
            let (label, detail, is_main_bot, last_message_at) =
                describe_thread_label(snapshot, &t.id);
            proj_candidates.push(ConversationTarget {
                thread_id: t.id.clone(),
                label,
                detail,
                host_id: thread_host_id(snapshot, &t.id),
                group: ConversationTargetGroup::Project,
                rank: 3,
                is_main_bot,
                last_message_at: last_message_at.max(t.created_at),
            });
        }
        proj_candidates.sort_by(|a, b| {
            b.last_message_at
                .cmp(&a.last_message_at)
                .then_with(|| a.thread_id.cmp(&b.thread_id))
        });
        for item in proj_candidates {
            if seen.insert(item.thread_id.clone()) {
                results.push(item);
            }
        }
    }

    // Tier 4: Main Bot on target host, then enabled custom bots on target host.
    let main_tid = crate::chats::state::find_main_thread_id_for_host(snapshot, &target_host);
    if !main_tid.is_empty()
        && thread_send_guard_error(snapshot, hosts, &main_tid).is_none()
        && seen.insert(main_tid.clone())
    {
        let (label, detail, _, last_message_at) = describe_thread_label(snapshot, &main_tid);
        results.push(ConversationTarget {
            thread_id: main_tid.clone(),
            label,
            detail: detail.or_else(|| Some("Main Bot".into())),
            host_id: thread_host_id(snapshot, &main_tid),
            group: ConversationTargetGroup::Bots,
            rank: 4,
            is_main_bot: true,
            last_message_at,
        });
    }

    let mut custom_bots: Vec<&canban_types::Bot> = snapshot
        .bots
        .iter()
        .filter(|b| {
            b.enabled
                && !crate::chats::state::is_main_bot(b)
                && snapshot.host_of(&b.id) == target_host
        })
        .collect();
    custom_bots.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    for bot in custom_bots {
        let tid = crate::chats::state::find_bot_primary_thread_id(snapshot, bot);
        if !tid.is_empty()
            && thread_send_guard_error(snapshot, hosts, &tid).is_none()
            && seen.insert(tid.clone())
        {
            let (label, detail, _, last_message_at) = describe_thread_label(snapshot, &tid);
            results.push(ConversationTarget {
                thread_id: tid.clone(),
                label,
                detail: detail.or_else(|| Some("Bot".into())),
                host_id: thread_host_id(snapshot, &tid),
                group: ConversationTargetGroup::Bots,
                rank: 5,
                is_main_bot: false,
                last_message_at,
            });
        }
    }

    results
}

/// The same path may have independent index and working-directory patches.
pub fn file_key(file: &Value) -> String {
    diff_key(
        file["section"].as_str().unwrap_or(""),
        file["filename"].as_str().unwrap_or(""),
    )
}
pub fn diff_key(section: &str, path: &str) -> String {
    if section.is_empty() {
        path.to_owned()
    } else {
        format!("{section}\0{path}")
    }
}

/// Extreme diffs above this line count start collapsed by default (GitHub-style),
/// while expanding renders the complete patch without mid-file truncation.
pub const LARGE_DIFF_AUTO_FOLD_LINES: usize = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoFoldReason {
    Generated,
    LargeDiff(usize),
}

pub fn is_generated_or_lock_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        base,
        "cargo.lock"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "gemfile.lock"
            | "poetry.lock"
            | "uv.lock"
            | "pipfile.lock"
            | "composer.lock"
            | "go.sum"
            | "podfile.lock"
            | "packages.lock.json"
            | "flake.lock"
            | "mix.lock"
            | "pubspec.lock"
            | "gradle.lockfile"
    ) {
        return true;
    }
    lower.ends_with(".min.js")
        || lower.ends_with(".min.mjs")
        || lower.ends_with(".min.css")
        || lower.ends_with(".js.map")
        || lower.ends_with(".css.map")
        || lower.ends_with(".pb.go")
        || lower.ends_with(".pb.rs")
        || lower.ends_with(".g.dart")
        || lower.ends_with(".freezed.dart")
        || lower.ends_with(".snap")
}

pub fn auto_fold_reason(file: &Value, hunks: Option<&[DiffHunk]>) -> Option<AutoFoldReason> {
    let path = file["filename"].as_str().unwrap_or("");
    if is_generated_or_lock_path(path) {
        return Some(AutoFoldReason::Generated);
    }
    let line_count = if let Some(hs) = hunks {
        hs.iter().map(|h| h.lines.len() + 1).sum()
    } else {
        let patch = file["patch"].as_str().unwrap_or("");
        let stat_sum = (file["additions"].as_u64().unwrap_or(0)
            + file["deletions"].as_u64().unwrap_or(0)) as usize;
        if stat_sum > LARGE_DIFF_AUTO_FOLD_LINES {
            stat_sum
        } else {
            patch.bytes().filter(|&b| b == b'\n').count() + usize::from(!patch.is_empty())
        }
    };
    (line_count > LARGE_DIFF_AUTO_FOLD_LINES).then_some(AutoFoldReason::LargeDiff(line_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_unified_hunks_handles_multiple_hunks_and_dynamic_headers() {
        let patch = concat!(
            "@@ -10,3 +10,4 @@ fn top_fn() {\n",
            " ctx1\n",
            "+added\n",
            " ctx2\n",
            " ctx3\n",
            "@@ -50,2 +51,2 @@ fn second_fn() {\n",
            "-old\n",
            "+new\n",
            " tail\n",
        );
        let hunks = parse_unified_hunks(patch);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].entry_old(), 10);
        assert_eq!(hunks[0].entry_new(), 10);
        assert_eq!(hunks[0].exit_old(), 13);
        assert_eq!(hunks[0].exit_new(), 14);
        assert_eq!(hunks[1].entry_old(), 50);
        assert_eq!(hunks[1].entry_new(), 51);
        assert_eq!(
            hunks[1].formatted_header(20),
            "@@ -30,22 +31,22 @@ fn second_fn() {"
        );
        // Gap between hunk 0 and hunk 1 has identical old/new length (37 lines).
        assert_eq!(
            hunks[1].entry_old() - hunks[0].exit_old(),
            hunks[1].entry_new() - hunks[0].exit_new()
        );

        let pure_insert = parse_unified_hunks("@@ -10,0 +11,2 @@\n+a\n+b");
        assert_eq!(pure_insert[0].entry_old(), 11);
        assert_eq!(pure_insert[0].entry_new(), 11);
        assert_eq!(pure_insert[0].exit_old(), 11);
        assert_eq!(pure_insert[0].exit_new(), 13);

        let single_line = parse_unified_hunks("@@ -1 +1 @@\n-a\n+b");
        assert_eq!(single_line[0].old_count, 1);
        assert_eq!(single_line[0].new_count, 1);
        assert_eq!(single_line[0].exit_old(), 2);
        assert_eq!(single_line[0].exit_new(), 2);
    }

    #[test]
    fn auto_fold_detects_lockfiles_generated_assets_and_extreme_diffs() {
        assert_eq!(
            auto_fold_reason(
                &json!({"filename": "Cargo.lock", "patch": "@@ -1 +1 @@\n+a"}),
                None
            ),
            Some(AutoFoldReason::Generated)
        );
        assert_eq!(
            auto_fold_reason(
                &json!({"filename": "web/dist/app.min.js", "patch": "@@ -1 +1 @@\n+a"}),
                None
            ),
            Some(AutoFoldReason::Generated)
        );
        assert_eq!(
            auto_fold_reason(
                &json!({"filename": "src/feature.rs", "additions": 1200, "deletions": 0, "patch": "@@ -0,0 +1,2 @@\n+a\n+b"}),
                None
            ),
            None
        );
        assert!(matches!(
            auto_fold_reason(
                &json!({"filename": "src/huge.rs", "additions": 5001, "deletions": 0, "patch": "@@ -0,0 +1,2 @@\n+a\n+b"}),
                None
            ),
            Some(AutoFoldReason::LargeDiff(_))
        ));
    }
}
