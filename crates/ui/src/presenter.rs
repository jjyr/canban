use crate::drafts::Draft;
pub mod submission;
use canban_types::Event;
use canban_types::*;
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::Arc,
};
pub use submission::{CommittedWrites, InFlightMutation, InFlightMutationKind, InFlightMutations};

#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
pub(crate) async fn blocking<F, T>(f: F) -> Result<T, &'static str>
where
    F: FnOnce() -> T + 'static,
{
    Ok(f())
}

pub const REPORT_BODY_CACHE_CAP: usize = 128;
pub const LINK_PREVIEW_CACHE_CAP: usize = 128;
pub const PARSED_MARKDOWN_CACHE_CAP: usize = 192;
pub const MAX_CACHED_MARKDOWN_BYTES: usize = 256 * 1024;
const PREFETCH_REPORT_BATCH_LIMIT: usize = 48;

type DispatchFuture = Pin<Box<dyn Future<Output = anyhow::Result<Value>>>>;
type RpcDispatcher = Rc<dyn Fn(&'static str, Value, String) -> DispatchFuture>;
type CachedReadHook = Rc<dyn Fn(&str, &Value, Option<&str>) -> Option<Value>>;
type SnapshotFuture = Pin<Box<dyn Future<Output = anyhow::Result<Option<Snapshot>>>>>;
type SnapshotFetcher = Rc<dyn Fn() -> SnapshotFuture>;

#[derive(Clone)]
pub(crate) struct WindowRpc {
    ids: Arc<dyn IdGen>,
    dispatch: RpcDispatcher,
}

/// Returns `true` when `msg` indicates a transient transport or connectivity failure
/// (network drop, timeout, offline/reconnecting, HTTP 408/429/500/502/503/504), rather than
/// a permanent client/domain error (HTTP 400/401/403/404/409/422, revision conflicts, etc.).
///
/// Evaluated in four strict precedence tiers so reverse-proxy transient HTTP responses whose
/// body mentions `"not found"` or `"conflict"` (e.g. `"HTTP 502: upstream not found"`) are
/// never misclassified as permanent errors.
pub fn is_transient_connectivity_error(msg: &str) -> bool {
    let lower = msg.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    // Tier 1: Explicit permanent HTTP 4xx status codes (excluding 408/429) and auth denials.
    for permanent_http in [
        "http 400",
        "http 401",
        "http 403",
        "http 404",
        "http 409",
        "http 422",
        "status 400",
        "status 401",
        "status 403",
        "status 404",
        "status 409",
        "status 422",
        "400 bad request",
        "401 unauthorized",
        "403 forbidden",
        "404 not found",
        "409 conflict",
        "session expired",
        "unauthorized",
        "forbidden",
        "not permitted",
    ] {
        if lower.contains(permanent_http) {
            return false;
        }
    }
    // Tier 2: Explicit transient HTTP status codes (take precedence over body substrings).
    for transient_http in [
        "http 408",
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "status 408",
        "status 429",
        "status 500",
        "status 502",
        "status 503",
        "status 504",
        "408 request timeout",
        "429 too many requests",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway timeout",
    ] {
        if lower.contains(transient_http) {
            return true;
        }
    }
    // Tier 3: Broad permanent domain phrases (when no transient HTTP status code was present).
    for permanent_domain in ["revision conflict", "conflict", "not found", "bad request"] {
        if lower.contains(permanent_domain) {
            return false;
        }
    }
    // Tier 4: Broad transient transport phrases.
    for transient in [
        "network request failed",
        "network error",
        "failed to fetch",
        "load failed",
        "timeout",
        "timed out",
        "offline",
        "disconnected",
        "connection refused",
        "connection reset",
        "connection closed",
        "broken pipe",
        "stream reset",
        "unreachable",
        "reconnecting",
        "temporarily unavailable",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "too many requests",
        "request timeout",
        "econnrefused",
        "econnreset",
        "etimedout",
        "enetunreach",
        "ehostunreach",
        "websocket",
    ] {
        if lower.contains(transient) {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedReportBody {
    pub version: u64,
    pub body: String,
}

pub(crate) fn format_incomplete_outcome(method: &str, value: &Value) -> String {
    if let Some(msg) = value["message"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("{method}: {msg}");
    }
    if let Some(state) = value["state"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if state == "closing" {
            return format!(
                "{method}: close still in progress (state=closing); inspect before retrying"
            );
        }
        return format!("{method}: unexpected state '{state}'; inspect before retrying");
    }
    let raw = value.to_string();
    let summary: String = raw.chars().take(120).collect();
    if raw.chars().count() > 120 {
        format!("{method}: unexpected response ({summary}…); inspect before retrying")
    } else {
        format!("{method}: unexpected response ({summary}); inspect before retrying")
    }
}

pub fn event_body_version(event: &canban_types::Event) -> u64 {
    event.data["edited_at"]
        .as_u64()
        .or_else(|| event.data["revision"].as_u64())
        .unwrap_or(event.created_at)
}

pub const DESKTOP_CARD_TIMELINE_MAX_ENTRIES: usize = 24;
pub const DESKTOP_CARD_TIMELINE_MAX_EVENTS: usize = 300;
pub const DESKTOP_CARD_TIMELINE_MAX_EXPANDED_EVENTS: usize = 4_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CardTimelineState {
    pub events: Vec<Event>,
    pub oldest_seq: Option<u64>,
    pub highwater: u64,
    pub has_more_before: bool,
    pub loading: bool,
    pub loading_older: bool,
    pub initialized: bool,
    pub history_expanded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Location {
    #[serde(default)]
    pub new_draft: String,
    pub page: String,
    pub project: String,
    pub card: String,
    pub request: String,
    pub terminal: String,
    pub standalone: bool,
    pub terminal_card: String,
    #[serde(default)]
    pub card_tab: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<crate::review::RepositoryLocation>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RefreshPending {
    #[default]
    None,
    Runtime,
    Full,
}

#[cfg(not(feature = "native-client"))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstalledFonts {
    pub monospaced: Vec<String>,
    pub others: Vec<String>,
}

type ExternalUrlOpener = Rc<dyn Fn(String) -> bool>;

/// Window-scoped runtime/host hooks installed by desktop, web, or DST harnesses.
#[derive(Clone, Copy)]
pub(crate) struct UiHostHooks {
    pub(crate) rpc_dispatcher: Stored<Option<WindowRpc>>,
    pub(crate) external_url_opener: Stored<Option<ExternalUrlOpener>>,
    pub(crate) local_hostname_override: Stored<Option<Option<String>>>,
    pub(crate) cached_read_hook: Stored<Option<CachedReadHook>>,
    pub(crate) snapshot_fetcher: Stored<Option<SnapshotFetcher>>,
    pub(crate) refresh_needs_recovery: Stored<bool>,
}

impl UiHostHooks {
    fn new() -> Self {
        Self {
            rpc_dispatcher: stored(None),
            external_url_opener: stored(None),
            local_hostname_override: stored(None),
            cached_read_hook: stored(None),
            snapshot_fetcher: stored(None),
            refresh_needs_recovery: stored(false),
        }
    }
}

/// Crate-internal modal, popover, preview, and destructive-action confirmation signals.
#[derive(Clone, Copy)]
pub(crate) struct OverlaySignals {
    pub(crate) quick_open: Signal<bool>,
    pub(crate) project_picker: Signal<bool>,
    pub(crate) native_modal: Signal<bool>,
    pub(crate) open_popovers: Signal<usize>,
    pub(crate) theme_preview: Signal<Option<String>>,
    pub(crate) image_preview: Signal<Option<crate::image_preview::ImagePreview>>,
    /// Card header quick merge awaiting confirmation of a preview warning.
    pub(crate) quick_merge: Signal<Option<ReviewPreview>>,
    /// Card resolve action awaiting confirmation when active runs or unmerged branch changes exist.
    pub(crate) resolve_confirm: Signal<Option<crate::card::ResolveConfirm>>,
    pub(crate) worktree_modal: Signal<Option<String>>,
    pub(crate) worktree_promote: Signal<Option<String>>,
    pub(crate) worktree_remove_confirm: Signal<Option<String>>,
    pub(crate) project_archive_confirm: Signal<Option<String>>,
    pub(crate) project_restore_modal:
        Signal<Option<(String, crate::projects::ArchivedProjectSummary)>>,
    pub(crate) editing_comment: Signal<Option<String>>,
    pub(crate) deleting_comment: Signal<Option<String>>,
}

impl OverlaySignals {
    fn new() -> Self {
        Self {
            quick_open: signal(false),
            project_picker: signal(false),
            native_modal: signal(false),
            open_popovers: signal(0),
            theme_preview: signal(None),
            image_preview: signal(None),
            quick_merge: signal(None),
            resolve_confirm: signal(None),
            worktree_modal: signal(None),
            worktree_promote: signal(None),
            worktree_remove_confirm: signal(None),
            project_archive_confirm: signal(None),
            project_restore_modal: signal(None),
            editing_comment: signal(None),
            deleting_comment: signal(None),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn for_pane(self) -> Self {
        Self {
            quick_open: signal(false),
            project_picker: signal(false),
            quick_merge: signal(None),
            resolve_confirm: signal(None),
            editing_comment: signal(None),
            deleting_comment: signal(None),
            ..self
        }
    }

    fn has_blocking_untracked(self) -> bool {
        self.quick_open.get_untracked()
            || self.native_modal.get_untracked()
            || self.project_picker.get_untracked()
            || self.open_popovers.get_untracked() > 0
            || self.quick_merge.get_untracked().is_some()
            || self.resolve_confirm.get_untracked().is_some()
            || self.worktree_modal.get_untracked().is_some()
            || self.worktree_promote.get_untracked().is_some()
            || self.worktree_remove_confirm.get_untracked().is_some()
            || self.project_archive_confirm.get_untracked().is_some()
            || self.project_restore_modal.get_untracked().is_some()
    }

    fn has_blocking_tracked(self) -> bool {
        self.quick_open.get()
            || self.native_modal.get()
            || self.project_picker.get()
            || self.open_popovers.get() > 0
            || self.quick_merge.get().is_some()
            || self.resolve_confirm.get().is_some()
            || self.worktree_modal.get().is_some()
            || self.worktree_promote.get().is_some()
            || self.worktree_remove_confirm.get().is_some()
            || self.project_archive_confirm.get().is_some()
            || self.project_restore_modal.get().is_some()
    }
}

/// Window-shared LRU caches for link previews, report bodies, parsed markdown, and recent destinations.
#[derive(Clone, Copy)]
pub(crate) struct UiCaches {
    pub(crate) recent_destinations: Stored<Vec<String>>,
    pub(crate) link_previews: Stored<crate::cache::LruCache<String, crate::links::CachedPreview>>,
    pub(crate) report_bodies: Stored<crate::cache::LruCache<(String, String), CachedReportBody>>,
    pub(crate) report_inflight: Stored<BTreeSet<(String, String)>>,
    pub(crate) parsed_markdown:
        Stored<crate::cache::LruCache<String, nsh_base::text_view::Document>>,
    pub(crate) mermaid_diagrams: Stored<
        crate::cache::LruCache<
            (String, &'static str),
            Option<canban_ui_kit::mermaid::RenderedMermaid>,
        >,
    >,
}

impl UiCaches {
    fn new() -> Self {
        Self {
            recent_destinations: stored(Vec::new()),
            link_previews: stored(crate::cache::LruCache::new(LINK_PREVIEW_CACHE_CAP)),
            report_bodies: stored(crate::cache::LruCache::new(REPORT_BODY_CACHE_CAP)),
            report_inflight: stored(BTreeSet::new()),
            parsed_markdown: stored(crate::cache::LruCache::new(PARSED_MARKDOWN_CACHE_CAP)),
            mermaid_diagrams: stored(crate::cache::LruCache::new(64)),
        }
    }
}

/// Window-shared utility bar payload, popup state, search query, and refresh epochs.
#[derive(Clone, Copy)]
pub(crate) struct UtilityBarState {
    pub(crate) data: Signal<Value>,
    pub(crate) popup: Signal<String>,
    pub(crate) query: Signal<String>,
    pub(crate) loading: Signal<bool>,
    pub(crate) epoch: Signal<u64>,
    pub(crate) usage_epoch: Signal<u64>,
}

impl UtilityBarState {
    fn new() -> Self {
        Self {
            data: signal(json!({"preferences":{"theme":"canban"},"awake":false})),
            popup: signal(String::new()),
            query: signal(String::new()),
            loading: signal(false),
            epoch: signal(0),
            usage_epoch: signal(0),
        }
    }
}

/// Crate-internal runtime agent catalog payload, synchronization state, and queued config operations.
#[derive(Clone, Copy)]
pub(crate) struct AgentCatalogSync {
    pub(crate) catalog: Signal<Value>,
    pub(crate) loading: Signal<bool>,
    pub(crate) config_epoch: Signal<u64>,
    pub(crate) catalog_epoch: Signal<u64>,
    pub(crate) loading_host: Stored<Option<String>>,
    pub(crate) requested: Stored<Option<String>>,
    pub(crate) pending_ops: Stored<Vec<(u64, Value)>>,
}

impl AgentCatalogSync {
    fn new() -> Self {
        Self {
            catalog: signal(Value::Null),
            loading: signal(false),
            config_epoch: signal(0),
            catalog_epoch: signal(0),
            loading_host: stored(None),
            requested: stored(None),
            pending_ops: stored(Vec::new()),
        }
    }
}

/// Overview drawer selection and fold state.
#[derive(Clone, Copy)]
pub(crate) struct OverviewState {
    pub(crate) selection: Signal<String>,
    pub(crate) closed: Signal<bool>,
    pub(crate) idle: Signal<bool>,
}

impl OverviewState {
    fn new() -> Self {
        Self {
            selection: signal(String::new()),
            closed: signal(false),
            idle: signal(false),
        }
    }
}

/// Archive browser search/fold state and archived project preview cache.
#[derive(Clone, Copy)]
pub(crate) struct ArchiveViewState {
    pub(crate) query: Signal<String>,
    pub(crate) folds: Signal<BTreeSet<String>>,
    pub(crate) projects_reload: Signal<u64>,
    pub(crate) projects_preview: Signal<Option<Vec<crate::projects::ArchivedProjectSummary>>>,
}

impl ArchiveViewState {
    fn new() -> Self {
        Self {
            query: signal(String::new()),
            folds: signal(BTreeSet::new()),
            projects_reload: signal(0),
            projects_preview: signal(None),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn for_pane(self) -> Self {
        Self {
            query: signal(String::new()),
            folds: signal(BTreeSet::new()),
            ..self
        }
    }
}

/// Diagnostics panel payload, logs payload, active log source, and loading flag.
#[derive(Clone, Copy)]
pub(crate) struct DiagnosticsUiState {
    pub(crate) data: Signal<Value>,
    pub(crate) logs: Signal<Value>,
    pub(crate) log_source: Signal<String>,
    pub(crate) loading: Signal<bool>,
}

impl DiagnosticsUiState {
    fn new() -> Self {
        Self {
            data: signal(Value::Null),
            logs: signal(Value::Null),
            log_source: signal("server".into()),
            loading: signal(false),
        }
    }
}

/// Multi-host reconnect epochs, paired devices preview, sync queue preview, and LAN/Tailscale discovery.
#[derive(Clone, Copy)]
pub(crate) struct HostPreviewState {
    /// Per-remote-host reconnect epoch bumped whenever a remote host transitions back
    /// to `Connected` or reports a new `reconnect_count`.
    pub(crate) connect_epochs: Signal<BTreeMap<String, u64>>,
    pub(crate) paired_devices: Signal<Option<PairedDevicesPreview>>,
    pub(crate) sync: Signal<Vec<SyncItemView>>,
    pub(crate) discovery: Signal<DiscoveryCatalog>,
    pub(crate) discovery_loading: Signal<bool>,
}

impl HostPreviewState {
    fn new() -> Self {
        Self {
            connect_epochs: signal(BTreeMap::new()),
            paired_devices: signal(None),
            sync: signal(Vec::new()),
            discovery: signal(DiscoveryCatalog::default()),
            discovery_loading: signal(false),
        }
    }
}

/// Paired read-only identity and memoized snapshot projection for a mounted Card view
/// (retained during exit animations so both stay in lockstep).
#[derive(Clone, Copy)]
pub(crate) struct CardViewMount {
    pub(crate) id: Signal<String>,
    pub(crate) card: Memo<Option<Card>>,
}

/// Crate-internal terminal drawer, rename/close dialogs, active close/sync sets, and entries memo.
#[derive(Clone, Copy)]
pub(crate) struct TerminalUiState {
    pub(crate) focus: Signal<u64>,
    pub(crate) rename: Signal<Option<String>>,
    pub(crate) close_confirm: Signal<Option<String>>,
    pub(crate) closing: Signal<BTreeSet<String>>,
    pub(crate) git_syncing: Signal<BTreeSet<String>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) entries: Memo<Vec<crate::terminals::Entry>>,
    pub(crate) card_context: Signal<String>,
    pub(crate) sidebar: Signal<bool>,
    pub(crate) width: Signal<f32>,
    pub(crate) recent: Stored<BTreeMap<String, String>>,
}

impl TerminalUiState {
    fn new(
        #[cfg(not(target_arch = "wasm32"))] entries: Memo<Vec<crate::terminals::Entry>>,
    ) -> Self {
        Self {
            focus: signal(0),
            rename: signal(None),
            close_confirm: signal(None),
            closing: signal(BTreeSet::new()),
            git_syncing: signal(BTreeSet::new()),
            #[cfg(not(target_arch = "wasm32"))]
            entries,
            card_context: signal(String::new()),
            sidebar: signal(true),
            width: signal(260.),
            recent: stored(BTreeMap::new()),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn for_pane(self) -> Self {
        Self {
            focus: signal(0),
            rename: signal(None),
            close_confirm: signal(None),
            card_context: signal(String::new()),
            sidebar: signal(false),
            width: signal(230.),
            ..self
        }
    }
}

/// New-card draft identity, submission counters, and editor focus trigger.
#[derive(Clone, Copy)]
pub(crate) struct CardDraftSubmitState {
    pub(crate) new_draft: Signal<String>,
    pub(crate) draft_epoch: Signal<u64>,
    pub(crate) draft_status: Signal<u64>,
    pub(crate) card_target: Signal<String>,
    pub(crate) card_submit: Signal<u64>,
    pub(crate) task_submit: Signal<u64>,
    pub(crate) editor_focus: Signal<u64>,
}

impl CardDraftSubmitState {
    fn new() -> Self {
        Self {
            new_draft: signal(String::new()),
            draft_epoch: signal(0),
            draft_status: signal(0),
            card_target: signal(String::new()),
            card_submit: signal(0),
            task_submit: signal(0),
            editor_focus: signal(0),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn for_pane(self) -> Self {
        Self {
            new_draft: signal(String::new()),
            card_target: signal(String::new()),
            card_submit: signal(0),
            task_submit: signal(0),
            editor_focus: signal(0),
            ..self
        }
    }
}

/// Derived reactive memos computed from `snapshot` and pane selection.
#[derive(Clone, Copy)]
pub(crate) struct SnapshotDerivedViews {
    pub(crate) card_status: Memo<Rc<BTreeMap<String, crate::index::CardStatusDigest>>>,
    pub(crate) link_lookup: Memo<Rc<crate::index::LinkLookup>>,
    pub(crate) known_tags: Memo<Rc<crate::index::KnownTagsIndex>>,
    pub(crate) overview_rows: Memo<Rc<Vec<canban_notifications::OverviewRow>>>,
    pub(crate) sound_items: Memo<Vec<String>>,
    pub(crate) reminder_counts: Memo<BTreeMap<String, canban_notifications::ReminderCount>>,
    pub(crate) active_card: Memo<Option<Card>>,
    pub(crate) active_project: Memo<Option<Project>>,
    pub(crate) github_account: Memo<GitHubAccount>,
}

impl SnapshotDerivedViews {
    #[cfg(not(target_arch = "wasm32"))]
    fn for_pane(
        self,
        snapshot: Signal<Snapshot>,
        project: Signal<String>,
        card: Signal<String>,
    ) -> Self {
        Self {
            active_card: computed(move || {
                let id = card.get();
                snapshot.with(|s| s.cards.iter().find(|c| c.id == id).cloned())
            }),
            active_project: computed(move || {
                let id = project.get();
                snapshot.with(|s| s.projects.iter().find(|p| p.id == id).cloned())
            }),
            ..self
        }
    }
}

/// Pane-local layout geometry, focus flags, and per-route scroll offsets.
#[derive(Clone, Copy)]
pub(crate) struct PaneLayoutState {
    pub(crate) scrolls: Stored<BTreeMap<String, Point<Points>>>,
    pub(crate) expanded: Signal<bool>,
    pub(crate) focused_card: Signal<bool>,
    pub(crate) board_width: Signal<f32>,
    pub(crate) card_terminal_width: Signal<f32>,
}

impl PaneLayoutState {
    fn new() -> Self {
        Self {
            scrolls: stored(BTreeMap::new()),
            expanded: signal(false),
            focused_card: signal(false),
            board_width: signal(700.0),
            card_terminal_width: signal(520.0),
        }
    }
}

/// Window-shared snapshot projection engine and entity-level in-flight mutation sets.
#[derive(Clone, Copy)]
pub(crate) struct OptimisticProjectionState {
    pub(crate) projection: Stored<submission::SnapshotProjection>,
    pub(crate) in_flight_entities: Signal<BTreeSet<String>>,
    pub(crate) in_flight_mutating_entities: Signal<BTreeSet<String>>,
}

impl OptimisticProjectionState {
    fn new() -> Self {
        Self {
            projection: stored(Default::default()),
            in_flight_entities: signal(BTreeSet::new()),
            in_flight_mutating_entities: signal(BTreeSet::new()),
        }
    }
}

/// Window-shared command concurrency, coalesced refresh queue, and sync epochs.
#[derive(Clone, Copy)]
pub(crate) struct RefreshCommandState {
    pub(crate) pending_methods: Signal<BTreeSet<&'static str>>,
    pub(crate) pending_concurrent: Stored<usize>,
    pub(crate) refresh_pending: Signal<RefreshPending>,
    pub(crate) pull_refresh_waiters: Stored<Vec<Signal<bool>>>,
    pub(crate) env_sync_epoch: Signal<u64>,
    pub(crate) activity_flush_seq: Signal<u64>,
}

impl RefreshCommandState {
    fn new() -> Self {
        Self {
            pending_methods: signal(BTreeSet::new()),
            pending_concurrent: stored(0),
            refresh_pending: signal(RefreshPending::None),
            pull_refresh_waiters: stored(Vec::new()),
            env_sync_epoch: signal(0),
            activity_flush_seq: signal(0),
        }
    }
}

/// Window-shared app update status payload and check/install busy flags.
#[derive(Clone, Copy)]
pub(crate) struct UpdateUiState {
    pub(crate) data: Signal<Value>,
    pub(crate) loading: Signal<bool>,
    pub(crate) busy: Signal<bool>,
}

impl UpdateUiState {
    fn new() -> Self {
        Self {
            data: signal(json!({"build":crate::backend::build_info(),"state":{}})),
            loading: signal(false),
            busy: signal(false),
        }
    }
}

/// Window-shared bounded LRU cache for paginated card timelines.
#[derive(Clone, Copy)]
pub(crate) struct CardTimelineCache {
    pub(crate) entries: Signal<BTreeMap<String, CardTimelineState>>,
    pub(crate) lru: Stored<Vec<String>>,
}

impl CardTimelineCache {
    fn new() -> Self {
        Self {
            entries: signal(BTreeMap::new()),
            lru: stored(Vec::new()),
        }
    }
}

/// Window-shared installed font catalog and loading state.
#[derive(Clone, Copy)]
pub(crate) struct FontCatalogState {
    #[cfg(feature = "native-client")]
    pub(crate) installed: Signal<Option<canban_terminal::InstalledFonts>>,
    #[cfg(not(feature = "native-client"))]
    pub(crate) installed: Signal<Option<InstalledFonts>>,
    pub(crate) loading: Signal<bool>,
}

impl FontCatalogState {
    fn new() -> Self {
        Self {
            installed: {
                #[cfg(feature = "native-client")]
                {
                    signal(canban_terminal::try_installed_fonts())
                }
                #[cfg(not(feature = "native-client"))]
                {
                    signal(None)
                }
            },
            loading: signal(false),
        }
    }
}

/// Pane-local run output drawer and review preview request epochs.
#[derive(Clone, Copy)]
pub(crate) struct OutputReviewState {
    pub(crate) output: Signal<String>,
    pub(crate) output_observed_at: Signal<Option<u64>>,
    pub(crate) output_request: Signal<u64>,
    pub(crate) review_request: Signal<u64>,
}

impl OutputReviewState {
    fn new() -> Self {
        Self {
            output: signal(String::new()),
            output_observed_at: signal(None),
            output_request: signal(0),
            review_request: signal(0),
        }
    }
}

/// Window-shared desktop notification delivery tracker and resync flag.
#[derive(Clone, Copy)]
pub(crate) struct NotificationSyncState {
    pub(crate) delivery: Stored<canban_notifications::DeliveryTracker>,
    pub(crate) resync: Stored<bool>,
}

impl NotificationSyncState {
    fn new() -> Self {
        Self {
            delivery: stored(Default::default()),
            resync: stored(true),
        }
    }
}

/// Per-pane mirror of host scheduler and terminal environment preferences.
#[derive(Clone, Copy)]
pub(crate) struct HostSchedulerPrefs {
    pub(crate) default_agent: Signal<String>,
    pub(crate) max_agents: Signal<usize>,
    pub(crate) idle_minutes: Signal<u64>,
    pub(crate) autopilot_card_cap: Signal<u32>,
    pub(crate) terminal_env_mode: Signal<HostTerminalEnvMode>,
}

impl HostSchedulerPrefs {
    fn from_config(cfg: &Config) -> Self {
        Self {
            default_agent: signal(cfg.default_agent.clone()),
            max_agents: signal(cfg.scheduler.max_agents),
            idle_minutes: signal(cfg.scheduler.idle_minutes),
            autopilot_card_cap: signal(cfg.scheduler.autopilot_card_cap),
            terminal_env_mode: signal(cfg.terminal_env_mode),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn for_pane(self) -> Self {
        Self {
            default_agent: signal(self.default_agent.get_untracked()),
            max_agents: signal(self.max_agents.get_untracked()),
            idle_minutes: signal(self.idle_minutes.get_untracked()),
            autopilot_card_cap: signal(self.autopilot_card_cap.get_untracked()),
            terminal_env_mode: signal(self.terminal_env_mode.get_untracked()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Ui {
    /// Commands outlive transient buttons/lists, but end with the window.
    pub owner: Owner,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) panes: crate::panes::Panes,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) pane_side: crate::panes::Side,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) files: crate::files::State,
    pub(crate) host_hooks: UiHostHooks,
    pub(crate) backend: Stored<Option<Arc<dyn crate::backend::UiBackend>>>,
    pub mobile_shell: Stored<bool>,
    pub reconnect_epoch: Signal<u64>,
    pub operation_error_transient: Signal<bool>,
    pub github: crate::github::Browser,
    pub chats: crate::chats::State,
    pub insights: crate::insights::State,
    #[cfg(not(target_arch = "wasm32"))]
    pub schedules: crate::schedules::State,
    #[cfg(not(target_arch = "wasm32"))]
    pub workflows: crate::workflows::State,
    pub review_state: crate::review::State,
    /// Optional host adapter for the reusable Board drop intent (Gallery uses local fixtures).
    #[cfg(not(target_arch = "wasm32"))]
    pub board_move: Stored<Option<crate::board::DropHandler>>,
    pub(crate) draft_submit: CardDraftSubmitState,
    pub(crate) app_update: UpdateUiState,
    pub(crate) utility_bar: UtilityBarState,
    #[cfg(not(target_arch = "wasm32"))]
    pub agent_popover: crate::components::agent_popover::AgentPopoverState,
    pub(crate) overlays: OverlaySignals,
    pub usage: Signal<Value>,
    pub usage_loading: Signal<bool>,
    pub terminal_selection: Signal<String>,
    pub terminal_tabs: Signal<Vec<String>>,
    pub(crate) terminals: TerminalUiState,
    pub operation_error: Signal<String>,
    pub backend_notice: Signal<String>,
    #[cfg(not(target_arch = "wasm32"))]
    pub history: Signal<crate::navigation::History>,
    pub card_standalone: Signal<bool>,
    pub card_tab: Signal<String>,
    pub search_query: Signal<String>,
    pub local_tags: Signal<BTreeSet<String>>,
    pub(crate) caches: UiCaches,
    pub snapshot: Signal<Snapshot>,
    pub snapshot_ready: Signal<bool>,
    pub index: Memo<Rc<crate::index::SnapshotIndex>>,
    pub(crate) views: SnapshotDerivedViews,
    pub reminders: Memo<Vec<canban_notifications::Reminder>>,
    pub bots: Memo<Vec<Bot>>,
    pub(crate) notifications: NotificationSyncState,
    pub runtimes: Signal<Vec<RuntimeConfig>>,
    pub all_runtimes: Signal<Vec<RuntimeConfig>>,
    pub onboarded: Signal<bool>,
    pub(crate) catalog_sync: AgentCatalogSync,
    pub(crate) scheduler_prefs: HostSchedulerPrefs,
    pub(crate) overview: OverviewState,
    pub card_event: Signal<Option<u64>>,
    pub project: Signal<String>,
    pub(crate) pending_remote_project:
        Stored<Option<crate::projects::selection::PendingRemoteRestore>>,
    pub(crate) archive: ArchiveViewState,
    pub card: Signal<String>,
    /// Read-only identity and card memo of a mounted Card, retained during its exit animation.
    pub(crate) card_view: Option<CardViewMount>,
    pub request: Signal<String>,
    pub page: Signal<String>,
    pub settings_section: Signal<String>,
    pub status: Signal<String>,
    pub toast: Signal<String>,
    pub toast_epoch: Signal<u64>,
    pub pending: Signal<bool>,
    pub(crate) sync_state: RefreshCommandState,
    /// Cards with a UI-initiated merge operation currently in flight.
    pub merging_cards: Signal<BTreeSet<String>>,
    /// Periodic wall-clock timestamp (ms) updated on a slow timer for non-realtime elapsed badges.
    pub runtime_clock: Signal<u64>,
    pub(crate) clock: Stored<Box<dyn Fn() -> u64>>,
    /// Shared minute-granularity clock (s) for utility bar usage countdowns.
    pub utility_clock: Signal<u64>,
    pub(crate) dwell: Stored<crate::activity::DwellMachine>,
    pub refreshing: Signal<bool>,
    pub snapshot_epoch: Signal<u64>,
    pub(crate) timelines: CardTimelineCache,
    pub(crate) optimistic: OptimisticProjectionState,
    pub in_flight_count: Signal<usize>,
    pub(crate) output_review: OutputReviewState,
    pub review: Signal<Option<ReviewPreview>>,
    pub drafts: Stored<BTreeMap<String, Draft>>,
    pub window_size: Signal<(f32, f32)>,
    pub narrow: Signal<bool>,
    pub(crate) layout: PaneLayoutState,
    pub card_terminal_focused: Signal<bool>,
    pub hosts: Signal<Vec<HostSummary>>,
    pub(crate) host_previews: HostPreviewState,
    pub settings_host: Signal<String>,
    pub new_project_host: Signal<Option<String>>,
    pub new_project_return_page: Signal<Option<String>>,
    pub(crate) fonts: FontCatalogState,
    pub(crate) diagnostics_ui: DiagnosticsUiState,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PairedDevicesPreview {
    pub devices: Vec<PairedDevice>,
    pub server_pubkey_fingerprint: Option<String>,
    pub tcp_enabled: bool,
    pub listening: bool,
    pub listen_addrs: Vec<String>,
    pub trust_tailscale_self: bool,
    pub generated_uri: Option<String>,
    pub generated_expires_at: Option<u64>,
}

impl Default for Ui {
    fn default() -> Self {
        Self::new()
    }
}
fn ordered_enabled_runtimes(all: &[RuntimeConfig], default_agent: &str) -> Vec<RuntimeConfig> {
    let mut enabled: Vec<RuntimeConfig> = all.iter().filter(|p| p.enabled).cloned().collect();
    enabled.sort_by_key(|p| {
        let rank = if p.id == default_agent {
            0usize
        } else if p.is_identity() {
            1
        } else {
            2
        };
        (rank, p.id.clone())
    });
    enabled
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceDismiss {
    CloseNewCard,
    CloseCard,
}

pub fn workspace_dismiss_action(page: &str, blocked: bool) -> Option<WorkspaceDismiss> {
    if blocked {
        return None;
    }
    match page {
        "new-card" => Some(WorkspaceDismiss::CloseNewCard),
        "card" => Some(WorkspaceDismiss::CloseCard),
        _ => None,
    }
}

/// RAII guard for an optimistic in-flight mutation registered via [`Ui::begin_in_flight_guard`].
///
/// Calling [`InFlightGuard::finish`] settles the mutation explicitly; if the guard is dropped
/// without `finish` (e.g., async task cancellation, owner disposal, or unwind), `Drop` releases
/// `op_id` via `finish_in_flight(op_id, false, None)` so `in_flight_entities` can never leak.
pub struct InFlightGuard {
    ui: Ui,
    op_id: u64,
}

impl InFlightGuard {
    pub fn new(ui: Ui, op_id: u64) -> Self {
        Self { ui, op_id }
    }

    pub fn op_id(&self) -> u64 {
        self.op_id
    }

    pub fn finish(mut self, ok: bool, failure_notice: Option<String>) {
        let op_id = std::mem::take(&mut self.op_id);
        self.ui.finish_in_flight(op_id, ok, failure_notice);
    }
}

#[derive(Default)]
struct ReactiveRuntimeProbe;

/// Returns whether an NSH reactive runtime is currently entered on this thread.
/// During whole-window / `Core` teardown, unfinished spawned futures are dropped
/// while `Runtime` itself is being dropped (outside `Runtime::enter()`), so RAII
/// `Drop` guards must skip signal cleanup when no runtime is entered.
pub(crate) fn reactive_runtime_entered() -> bool {
    try_global::<ReactiveRuntimeProbe>().is_some()
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let op_id = std::mem::take(&mut self.op_id);
        if op_id != 0 && reactive_runtime_entered() {
            self.ui.finish_in_flight(op_id, false, None);
        }
    }
}

// ---------------------------------------------------------------------------
// Atomic Snapshot Projection Boundary
//
// All snapshot reconciliation, committed-write overlays, and t=0ms in-flight
// optimistic mutations flow through `self.projection` (`SnapshotProjection`).
// Every reactive signal write (`snapshot`, `in_flight_*`, `settled_turns`) runs
// AFTER the `Stored<SnapshotProjection>` borrow is released so downstream
// effects can never trigger re-entrant `RefCell` borrows.
// ---------------------------------------------------------------------------
impl Ui {
    /// Apply a server snapshot without losing writes acknowledged since it was
    /// read (including remote hosts whose cached state has not caught up yet),
    /// while preserving any active t=0ms in-flight optimistic projections.
    pub fn accept_snapshot(self, snapshot: Snapshot) {
        self.accept_snapshot_at(snapshot, None);
    }

    /// Causality-aware variant of [`Self::accept_snapshot`] taking the
    /// `CommittedWrites::write_epoch` captured before the snapshot fetch started.
    pub fn accept_snapshot_at(self, snapshot: Snapshot, fetch_started_write_epoch: Option<u64>) {
        if let Some(projected) = self.apply_server_snapshot_at(snapshot, fetch_started_write_epoch)
        {
            self.snapshot.try_set(projected);
        }
    }

    pub fn committed_write_epoch(self) -> u64 {
        self.optimistic
            .projection
            .try_with(|proj| proj.write_epoch())
            .unwrap_or(0)
    }

    pub(crate) fn record_card_reads(self, reads: &[CardRead]) {
        let _ = self
            .optimistic
            .projection
            .try_with(|proj| proj.record_card_reads(reads));
    }

    pub(crate) fn apply_server_snapshot_at(
        self,
        snapshot: Snapshot,
        fetch_started_write_epoch: Option<u64>,
    ) -> Option<Snapshot> {
        let applied = self
            .optimistic
            .projection
            .try_with(|proj| proj.apply_server_snapshot(snapshot, fetch_started_write_epoch))?;
        crate::chats::state::reconcile_settled_turns_with_snapshot(self, applied.reconciled_base());
        Some(applied.projected)
    }

    fn apply_in_flight_transition(self, transition: submission::InFlightTransition) {
        let _ = self
            .optimistic
            .in_flight_entities
            .try_set(transition.signals.entities);
        let _ = self
            .optimistic
            .in_flight_mutating_entities
            .try_set(transition.signals.mutating_entities);
        let _ = self.in_flight_count.try_set(transition.signals.count);
        if let Some(projected) = transition.projected {
            let _ = self.snapshot.try_set(projected);
        }
    }

    fn overlay_committed_projection(self) {
        let projected = self.snapshot.with_untracked(|current| {
            self.optimistic
                .projection
                .try_with(|proj| proj.overlay_committed(current))
        });
        if let Some(projected) = projected {
            let _ = self.snapshot.try_set(projected);
        }
    }

    pub fn is_entity_pending(self, entity_id: &str) -> bool {
        self.optimistic
            .in_flight_entities
            .with(|s| s.contains(entity_id))
    }

    pub fn is_entity_pending_untracked(self, entity_id: &str) -> bool {
        self.optimistic
            .in_flight_entities
            .with_untracked(|s| s.contains(entity_id))
    }

    /// Whether a non-read mutation (excluding passive `NotificationsRead` /
    /// `NotificationsReadAll` / `ThreadMarkRead`) is currently in flight for `entity_id`.
    pub fn is_entity_mutating(self, entity_id: &str) -> bool {
        self.optimistic
            .in_flight_mutating_entities
            .with(|s| s.contains(entity_id))
    }

    pub fn is_entity_mutating_untracked(self, entity_id: &str) -> bool {
        self.optimistic
            .in_flight_mutating_entities
            .with_untracked(|s| s.contains(entity_id))
    }

    pub fn in_flight_mutation_count(self) -> usize {
        self.in_flight_count.get()
    }

    pub fn pending_committed_autopilot_count(self) -> usize {
        self.optimistic
            .projection
            .try_with(|proj| proj.committed().pending_autopilot_count())
            .unwrap_or(0)
    }

    pub fn pending_committed_queued_workflow_count(self) -> usize {
        self.optimistic
            .projection
            .try_with(|proj| proj.committed().pending_queued_workflow_count())
            .unwrap_or(0)
    }

    pub fn begin_in_flight(
        self,
        entity_id: impl Into<String>,
        kind: submission::InFlightMutationKind,
    ) -> u64 {
        let transition = self.snapshot.with_untracked(|current| {
            self.optimistic
                .projection
                .try_with(|proj| proj.begin_in_flight(current, entity_id, kind))
        });
        let Some(transition) = transition else {
            return 0;
        };
        let op_id = transition.op_id;
        self.apply_in_flight_transition(transition);
        op_id
    }

    /// Registers an optimistic in-flight mutation and returns an RAII [`InFlightGuard`]
    /// that automatically releases `op_id` on drop if the async task is cancelled or panics.
    pub fn begin_in_flight_guard(
        self,
        entity_id: impl Into<String>,
        kind: submission::InFlightMutationKind,
    ) -> InFlightGuard {
        let op_id = self.begin_in_flight(entity_id, kind);
        InFlightGuard::new(self, op_id)
    }

    pub fn finish_in_flight(self, op_id: u64, ok: bool, failure_notice: Option<String>) {
        if op_id == 0 {
            if !ok && let Some(msg) = failure_notice {
                self.notify_error(msg);
            }
            return;
        }
        if let Some(transition) = self
            .optimistic
            .projection
            .try_with(|proj| proj.finish_in_flight(op_id))
        {
            self.apply_in_flight_transition(transition);
        }
        if !ok && let Some(msg) = failure_notice {
            self.notify_error(msg);
        }
    }

    pub fn record_committed_write(self, method: &'static str, reply: &Value, host: &str) {
        let remote_write_gen = self.remote_write_gen(host);
        let projected = self.snapshot.with_untracked(|current| {
            self.optimistic.projection.try_with(|proj| {
                proj.record_committed_write(method, reply, host, remote_write_gen);
                proj.overlay_committed(current)
            })
        });
        if let Some(projected) = projected {
            let _ = self.snapshot.try_set(projected);
        }
    }

    pub(crate) fn accept_runtime_state_at(
        self,
        runtime: RuntimeState,
        fetch_started_write_epoch: Option<u64>,
    ) -> bool {
        let now_ms = self.now_ms();
        let Some(applied) = self
            .snapshot
            .with_untracked(|displayed| {
                self.optimistic.projection.try_with(|proj| {
                    proj.apply_runtime_state(displayed, |base, writes| {
                        apply_runtime_state_to_snapshot_with_epoch(
                            base,
                            runtime,
                            writes,
                            now_ms,
                            fetch_started_write_epoch,
                        )
                    })
                })
            })
            .flatten()
        else {
            return false;
        };
        crate::chats::state::reconcile_settled_turns_with_snapshot(self, applied.reconciled_base());
        let next = applied.projected;
        let summaries = self.resolved_host_summaries(&next);
        let different = self.snapshot.with_untracked(|old| old != &next);
        let hosts_changed =
            !summaries.is_empty() && self.hosts.with_untracked(|old| *old != summaries);
        if different || hosts_changed {
            batch(move || {
                if hosts_changed {
                    self.hosts.try_set(summaries);
                }
                if different {
                    self.runtime_clock.try_set(self.now_ms());
                    self.snapshot.try_set(next);
                }
            });
        }
        true
    }

    pub fn apply_config(self, cfg: &Config) {
        let unchanged = self
            .scheduler_prefs
            .default_agent
            .with_untracked(|v| v == &cfg.default_agent)
            && self.onboarded.get_untracked() == cfg.onboarded
            && self.all_runtimes.with_untracked(|v| v == &cfg.runtimes)
            && self.scheduler_prefs.max_agents.get_untracked() == cfg.scheduler.max_agents
            && self.scheduler_prefs.idle_minutes.get_untracked() == cfg.scheduler.idle_minutes
            && self.scheduler_prefs.autopilot_card_cap.get_untracked()
                == cfg.scheduler.autopilot_card_cap
            && self.scheduler_prefs.terminal_env_mode.get_untracked() == cfg.terminal_env_mode;
        if unchanged {
            return;
        }
        batch(move || {
            self.scheduler_prefs
                .default_agent
                .set(cfg.default_agent.clone());
            self.onboarded.set(cfg.onboarded);
            self.all_runtimes.set(cfg.runtimes.clone());
            self.runtimes
                .set(ordered_enabled_runtimes(&cfg.runtimes, &cfg.default_agent));
            self.scheduler_prefs
                .max_agents
                .set(cfg.scheduler.max_agents);
            self.scheduler_prefs
                .idle_minutes
                .set(cfg.scheduler.idle_minutes);
            self.scheduler_prefs
                .autopilot_card_cap
                .set(cfg.scheduler.autopilot_card_cap);
            self.scheduler_prefs
                .terminal_env_mode
                .set(cfg.terminal_env_mode);
        });
    }

    pub(crate) fn update_runtimes(self, f: impl FnOnce(&mut Vec<RuntimeConfig>, &mut String)) {
        let mut all = self.all_runtimes.get_untracked();
        let mut def = self.scheduler_prefs.default_agent.get_untracked();
        f(&mut all, &mut def);
        let enabled = ordered_enabled_runtimes(&all, &def);
        batch(move || {
            self.scheduler_prefs.default_agent.set(def);
            self.all_runtimes.set(all);
            self.runtimes.set(enabled);
        });
    }

    /// Tracked Card `@mention` targets: enabled Bots (`@<bot.slug>`) only.
    pub fn mention_targets(self) -> Vec<RuntimeConfig> {
        let bots = self.bots.get();
        enabled_bot_targets(&bots)
    }

    /// Untracked Card `@mention` targets: enabled Bots (`@<bot.slug>`) only.
    pub fn mention_targets_untracked(self) -> Vec<RuntimeConfig> {
        let bots = self.snapshot.with_untracked(|s| s.bots.clone());
        enabled_bot_targets(&bots)
    }
    pub fn active_project_host(self) -> String {
        let pid = self.project.get_untracked();
        if pid.is_empty() {
            return "local".into();
        }
        self.snapshot
            .with_untracked(|s| s.project_host(&pid).to_owned())
    }
    /// Reactive counterpart to [`Self::active_project_host`] that subscribes to project,
    /// snapshot, and (on pure-remote mobile) host-list updates.
    pub fn active_project_host_tracked(self) -> String {
        let pid = self.project.get();
        #[cfg(not(target_arch = "wasm32"))]
        let pure_remote = self.backend().is_some_and(|b| b.remote_client().is_some());
        #[cfg(target_arch = "wasm32")]
        let pure_remote = false;

        if !pid.is_empty() {
            let resolved = self.snapshot.with(|s| s.project_host(&pid).to_owned());
            if !pure_remote || resolved != "local" {
                return resolved;
            }
            if let Some((h, _)) = canban_types::split_qualified_host_id(&pid)
                && h != "local"
                && self.hosts.with(|hosts| hosts.iter().any(|x| x.id == h))
            {
                return h.to_owned();
            }
        }
        if pure_remote {
            return self.hosts.with(|hosts| {
                hosts
                    .iter()
                    .find(|h| !h.is_local && h.is_connected())
                    .or_else(|| hosts.iter().find(|h| !h.is_local))
                    .map(|h| h.id.clone())
                    .unwrap_or_default()
            });
        }
        "local".into()
    }
    pub fn is_active_project_offline(self) -> bool {
        let pid = self.project.get();
        if pid.is_empty() {
            return false;
        }
        self.snapshot
            .with(|s| s.is_host_offline(s.project_host(&pid)))
    }
    pub fn effective_config_host(self) -> String {
        let page = self.page.get_untracked();
        if page == "settings" || page == "agent-setup" {
            let h = self.settings_host.get_untracked();
            if h.is_empty() { "local".into() } else { h }
        } else {
            self.active_project_host()
        }
    }
    pub fn spawn<T: 'static>(self, future: impl std::future::Future<Output = T> + 'static) {
        self.owner.run(|| {
            spawn(future);
        });
    }
    pub fn clear_output(self) {
        batch(move || {
            self.output_review
                .output_request
                .set(self.output_review.output_request.get_untracked() + 1);
            self.output_review.output.set(String::new());
            self.output_review.output_observed_at.set(None);
        });
    }
    pub fn new_card(self) {
        if self.page.get_untracked() == "new-card" {
            return;
        }
        batch(move || {
            self.utility_bar.popup.set(String::new());
            #[cfg(not(target_arch = "wasm32"))]
            self.agent_popover.close();
            self.overlays.quick_open.set(false);
            self.draft_submit
                .new_draft
                .set(format!("new-card:{}", id()));
            self.draft_submit
                .card_target
                .set(self.project.get_untracked());
            self.navigate("new-card");
        });
    }
    /// Resolve only the visible Card/Terminal when the user clicks Board or Git.
    /// This is a navigation target, not a separately maintained default Project.
    pub(crate) fn navigation_project(self) -> Option<String> {
        let project = match self.page.get_untracked().as_str() {
            "card" => untracked(|| self.current_card()).map(|c| c.project_id),
            _ => None,
        };
        project.filter(|id| {
            self.snapshot
                .with_untracked(|s| s.projects.iter().any(|p| &p.id == id))
        })
    }
    pub fn open_board(self) {
        batch(|| {
            if let Some(project) = self.navigation_project() {
                self.project.set(project);
            }
            if self.page.get_untracked() == "card" {
                self.close_card();
            } else {
                self.navigate("board");
            }
        });
    }
    pub fn navigate(self, page: &str) {
        let dest = page.to_owned();
        batch(move || {
            #[cfg(not(target_arch = "wasm32"))]
            self.agent_popover.close();
            self.card_standalone.set(false);
            if dest != "review" {
                self.review_state.repository_picker.set(false);
            }
            if dest == "new-project" {
                let current = self.page.get_untracked();
                if current != "new-project" && !current.is_empty() {
                    self.new_project_return_page.set(Some(current));
                }
            } else if self.page.get_untracked() == "new-project" {
                self.new_project_host.set(None);
                self.new_project_return_page.set(None);
            }
            self.clear_output();
            self.output_review
                .review_request
                .set(self.output_review.review_request.get_untracked() + 1);
            self.page.set(dest);
        });
    }
    pub fn open_settings_section(self, section: &str) {
        let sec = section.to_owned();
        batch(move || {
            self.settings_section.set(sec);
            self.navigate("settings");
        });
    }
    pub fn open_new_project(self, host_id: Option<String>) {
        batch(move || {
            self.new_project_host.set(host_id);
            self.navigate("new-project");
        });
    }
    pub fn new_project_return_destination(self) -> String {
        self.new_project_return_page
            .get_untracked()
            .filter(|p| !p.is_empty() && p != "new-project")
            .unwrap_or_else(|| "board".to_owned())
    }
    pub fn set_popover_open(self, open: bool) {
        untracked(|| {
            if let Some(cur) = self.overlays.open_popovers.try_get() {
                let next = if open {
                    cur.saturating_add(1)
                } else {
                    cur.saturating_sub(1)
                };
                let _ = self.overlays.open_popovers.try_set(next);
            }
        });
    }
    pub fn has_blocking_overlay(self) -> bool {
        let base = self.overlays.has_blocking_untracked()
            || !self.utility_bar.popup.get_untracked().is_empty()
            || self.chats.popovers.any_composer_popover_open_untracked()
            || self.review_state.repository_picker.get_untracked()
            || self.terminals.rename.get_untracked().is_some()
            || self.terminals.close_confirm.get_untracked().is_some()
            || self.review_state.discard_confirm.get_untracked().is_some();
        #[cfg(not(target_arch = "wasm32"))]
        {
            base || self.agent_popover.open_card.get_untracked().is_some()
                || self.files.has_modal_open_untracked()
                || self.schedules.create_modal.get_untracked()
                || self.schedules.yaml_open.get_untracked()
                || self.schedules.agent_open.get_untracked()
                || self.schedules.artifact.with_untracked(Option::is_some)
        }
        #[cfg(target_arch = "wasm32")]
        {
            base
        }
    }
    pub fn has_blocking_overlay_tracked(self) -> bool {
        let base = self.overlays.has_blocking_tracked()
            || !self.utility_bar.popup.get().is_empty()
            || self.chats.popovers.any_composer_popover_open()
            || self.review_state.repository_picker.get()
            || self.terminals.rename.get().is_some()
            || self.terminals.close_confirm.get().is_some()
            || self.review_state.discard_confirm.get().is_some();
        #[cfg(not(target_arch = "wasm32"))]
        {
            base || self.agent_popover.open_card.get().is_some()
                || self.files.has_modal_open()
                || self.schedules.create_modal.get()
                || self.schedules.yaml_open.get()
                || self.schedules.agent_open.get()
                || self.schedules.artifact.with(Option::is_some)
        }
        #[cfg(target_arch = "wasm32")]
        {
            base
        }
    }
    pub fn close_card(self) {
        batch(move || {
            self.overlays.editing_comment.set(None);
            self.overlays.deleting_comment.set(None);
            self.card_tab.set(String::new());
            self.card_terminal_focused.set(false);
            self.card.set(String::new());
            self.card_standalone.set(false);
            self.clear_output();
            self.page.set("board".into());
        });
    }
    pub fn dismiss_workspace_pane(self) {
        match workspace_dismiss_action(&self.page.get_untracked(), self.has_blocking_overlay()) {
            Some(WorkspaceDismiss::CloseNewCard) => self.navigate("board"),
            Some(WorkspaceDismiss::CloseCard) => self.close_card(),
            None => {}
        }
    }
    #[cfg(target_arch = "wasm32")]
    pub fn new() -> Self {
        Self::with_clock(|| nsh_core::time::unix_ms().max(0.0) as u64)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn new() -> Self {
        Self::with_clock(now)
    }

    pub(crate) fn now_ms(self) -> u64 {
        self.clock.with(|now| now())
    }

    /// Use a window-scoped local hostname override for deterministic simulation testing.
    pub fn set_local_hostname_override(self, hostname: Option<String>) {
        self.host_hooks
            .local_hostname_override
            .replace(Some(hostname));
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn local_hostname_override(self) -> Option<Option<String>> {
        self.host_hooks
            .local_hostname_override
            .with(|host| host.clone())
    }

    /// Use a window-scoped external URL opener for deterministic simulation testing.
    pub fn set_external_url_opener(self, opener: impl Fn(String) -> bool + 'static) {
        self.host_hooks
            .external_url_opener
            .replace(Some(Rc::new(opener)));
    }

    pub(crate) fn has_external_url_opener(self) -> bool {
        self.host_hooks
            .external_url_opener
            .with(|opener| opener.is_some())
    }

    /// Opens a validated `http://` or `https://` URL in the browser.
    /// Non-HTTP(S) schemes (including `file://`, `javascript:`, `data:`) are rejected.
    pub(crate) fn open_external_url(self, url: String) {
        self.open_external_url_with_error(url, "Could not open the link in your browser");
    }

    pub(crate) fn open_external_url_with_error(self, url: String, error_message: &'static str) {
        let Ok(parsed) = url::Url::parse(url.trim()) else {
            return;
        };
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return;
        }
        let target: String = parsed.into();
        let custom = self
            .host_hooks
            .external_url_opener
            .with(|opener| opener.clone());
        self.spawn(async move {
            let opened = if let Some(opener) = custom {
                opener(target)
            } else {
                #[cfg(feature = "local-host")]
                {
                    matches!(
                        blocking(move || crate::platform::open_external(&target)).await,
                        Ok(Ok(()))
                    )
                }
                #[cfg(not(feature = "local-host"))]
                {
                    nsh_core::prelude::open_url(target).await
                }
            };
            if !opened {
                let _ = self.operation_error.try_set(error_message.into());
            }
        });
    }

    pub fn set_mobile_shell(self, mobile: bool) {
        let _ = self.mobile_shell.try_with(|slot| *slot = mobile);
    }

    pub fn is_mobile_shell(self) -> bool {
        self.mobile_shell.try_with(|slot| *slot).unwrap_or(false)
    }

    pub fn bump_reconnect_epoch(self) {
        untracked(|| {
            if let Some(cur) = self.reconnect_epoch.try_get() {
                let _ = self.reconnect_epoch.try_set(cur.wrapping_add(1));
            }
        });
    }

    pub fn set_operation_error(self, message: impl Into<String>) {
        let msg = message.into();
        let transient = !msg.is_empty() && is_transient_connectivity_error(&msg);
        let _ = self.operation_error.try_set(msg);
        let _ = self.operation_error_transient.try_set(transient);
    }

    pub fn clear_operation_error(self) {
        let _ = self.operation_error.try_set(String::new());
        let _ = self.operation_error_transient.try_set(false);
    }
    /// Use a window-scoped RPC adapter for presenter dispatch.
    pub fn set_rpc_dispatcher<F, Fut>(self, ids: Arc<dyn IdGen>, dispatch: F)
    where
        F: Fn(&'static str, Value, String) -> Fut + 'static,
        Fut: Future<Output = anyhow::Result<Value>> + 'static,
    {
        let dispatcher: RpcDispatcher =
            Rc::new(move |method, params, project| Box::pin(dispatch(method, params, project)));
        self.host_hooks.rpc_dispatcher.replace(Some(WindowRpc {
            ids,
            dispatch: dispatcher,
        }));
    }

    /// Generate a client-side entity ID using the injected deterministic [`IdGen`] when a
    /// window-scoped RPC dispatcher is installed (DST), falling back to [`canban_types::id`].
    pub fn next_id(self) -> String {
        self.host_hooks
            .rpc_dispatcher
            .try_with(|slot| slot.as_ref().map(|w| w.ids.next_id()))
            .flatten()
            .unwrap_or_else(canban_types::id)
    }

    /// Install a `Ui`-scoped [`crate::backend::UiBackend`] (for per-seed DST isolation
    /// without touching the process-global `BACKEND` singleton).
    pub fn set_backend(self, backend: Arc<dyn crate::backend::UiBackend>) {
        self.backend.replace(Some(backend));
    }

    /// Return the `Ui`-scoped [`crate::backend::UiBackend`] if set, falling back to the
    /// process-global [`crate::backend::get()`].
    pub fn backend(self) -> Option<Arc<dyn crate::backend::UiBackend>> {
        self.backend
            .try_with(|slot| slot.clone())
            .flatten()
            .or_else(crate::backend::get)
    }

    /// Install an optional synchronous cached-read hook (primarily for DST / custom dispatchers).
    pub fn set_cached_read_hook<F>(self, hook: F)
    where
        F: Fn(&str, &Value, Option<&str>) -> Option<Value> + 'static,
    {
        self.host_hooks
            .cached_read_hook
            .replace(Some(Rc::new(hook)));
    }

    /// Synchronously read a cached RPC response via the `Ui`-scoped cache hook or active [`UiBackend`].
    pub fn cached_read(self, method: &str, params: &Value) -> Option<Value> {
        let project = self.project.try_get().unwrap_or_default();
        let active_project = (!project.is_empty()).then_some(project.as_str());
        if let Some(hook) = self
            .host_hooks
            .cached_read_hook
            .try_with(|slot| slot.clone())
            .flatten()
            && let Some(val) = hook(method, params, active_project)
        {
            return Some(val);
        }
        match self.backend() {
            Some(b) => b.cached_read(method, params, active_project),
            None => crate::backend::cached_read(method, params, active_project),
        }
    }

    /// Returns `true` when either a `Ui`-scoped backend or the global process/web backend is connected.
    pub fn is_backend_connected(self) -> bool {
        self.backend().is_some() || crate::backend::is_connected()
    }

    /// Subscribe to backend push events from the `Ui`-scoped backend if set, else global backend.
    pub fn subscribe_backend(
        self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<crate::backend::BackendEvent>> {
        self.backend()
            .map(|b| b.subscribe())
            .or_else(crate::backend::subscribe)
    }

    pub fn config_for_host(self, host_id: &str) -> Config {
        self.backend()
            .map(|b| b.config_for_host(host_id))
            .unwrap_or_else(|| crate::backend::config_for_host(host_id))
    }

    pub fn host_summaries(self) -> Vec<HostSummary> {
        self.backend()
            .map(|b| b.host_summaries())
            .unwrap_or_else(crate::backend::host_summaries)
    }

    pub fn remote_write_gen(self, host_id: &str) -> Option<u64> {
        if host_id.is_empty() || host_id == "local" {
            return None;
        }
        match self.backend() {
            Some(b) => b.remote_write_gen(host_id),
            None => crate::backend::remote_write_gen(host_id),
        }
    }

    pub fn resolve_target_host(
        self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
    ) -> String {
        self.backend()
            .map(|b| b.resolve_target_host(method, params, active_project_id))
            .unwrap_or_else(|| {
                crate::backend::resolve_target_host(method, params, active_project_id)
            })
    }

    pub fn server_notice(self) -> Option<String> {
        self.backend()
            .and_then(|b| b.server_notice())
            .or_else(crate::backend::server_notice)
    }

    pub fn home_for(self, host_id: &str) -> String {
        self.backend()
            .map(|b| b.home_for(host_id))
            .unwrap_or_else(|| crate::backend::home_for(host_id))
    }

    pub fn sync_items(self) -> Vec<SyncItemView> {
        self.backend()
            .map(|b| b.sync_items())
            .unwrap_or_else(crate::backend::sync_items)
    }

    pub fn sync_action(
        self,
        host_id: &str,
        mutation_id: &str,
        action: SyncAction,
    ) -> anyhow::Result<()> {
        if let Some(backend) = self.backend() {
            return backend.sync_action(host_id, mutation_id, action);
        }
        crate::backend::sync_action(host_id, mutation_id, action)
    }

    pub fn on_foreground(self) {
        if let Some(backend) = self.backend() {
            backend.on_foreground();
            return;
        }
        crate::backend::on_foreground();
    }

    pub async fn call_routed_async(
        self,
        method: &'static str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let dispatcher = self.host_hooks.rpc_dispatcher.with(|rpc| rpc.clone());
        if let Some(rpc) = dispatcher {
            let project = active_project_id
                .map(str::to_owned)
                .unwrap_or_else(|| self.project.try_get().unwrap_or_default());
            return (rpc.dispatch)(method, crate::with_ui_projection(method, params), project)
                .await;
        }
        crate::backend::call_routed_async_with(self.backend(), method, params, active_project_id)
            .await
    }

    pub async fn call_local_async(self, method: &str, params: Value) -> anyhow::Result<Value> {
        crate::backend::call_local_async_with(self.backend(), method, params).await
    }

    pub async fn merged_snapshot_if_changed_async(self) -> anyhow::Result<Option<Snapshot>> {
        crate::backend::merged_snapshot_if_changed_async_with(self.backend()).await
    }

    pub async fn merged_runtime_state_async(self) -> anyhow::Result<Option<RuntimeState>> {
        crate::backend::merged_runtime_state_async_with(self.backend()).await
    }

    /// Use a window-scoped snapshot fetcher for deterministic refresh & mutation testing.
    pub fn set_snapshot_fetcher<F, Fut>(self, fetch: F)
    where
        F: Fn() -> Fut + 'static,
        Fut: Future<Output = anyhow::Result<Option<Snapshot>>> + 'static,
    {
        let fetcher: SnapshotFetcher = Rc::new(move || Box::pin(fetch()));
        self.host_hooks.snapshot_fetcher.replace(Some(fetcher));
    }

    pub(crate) fn has_rpc_dispatcher(self) -> bool {
        self.host_hooks.rpc_dispatcher.with(|rpc| rpc.is_some()) || self.is_backend_connected()
    }

    pub(crate) fn has_snapshot_fetcher(self) -> bool {
        self.host_hooks.snapshot_fetcher.with(|f| f.is_some())
    }

    pub(crate) async fn fetch_merged_snapshot_if_changed(self) -> anyhow::Result<Option<Snapshot>> {
        let fetcher = self.host_hooks.snapshot_fetcher.with(|f| f.clone());
        if let Some(fetch) = fetcher {
            fetch().await
        } else {
            self.merged_snapshot_if_changed_async().await
        }
    }

    pub(crate) fn next_request_key(self) -> String {
        self.host_hooks
            .rpc_dispatcher
            .with(|rpc| rpc.as_ref().map_or_else(id, |rpc| rpc.ids.next_id()))
    }

    pub(crate) async fn call_in_window(
        self,
        method: &'static str,
        params: Value,
        project: String,
    ) -> anyhow::Result<Value> {
        let dispatcher = self.host_hooks.rpc_dispatcher.with(|rpc| rpc.clone());
        if let Some(rpc) = dispatcher {
            (rpc.dispatch)(method, crate::with_ui_projection(method, params), project).await
        } else {
            self.call_routed_async(method, params, Some(&project)).await
        }
    }

    pub(crate) async fn call_local_in_window(
        self,
        method: &'static str,
        params: Value,
    ) -> anyhow::Result<Value> {
        let dispatcher = self.host_hooks.rpc_dispatcher.with(|rpc| rpc.clone());
        if let Some(rpc) = dispatcher {
            (rpc.dispatch)(
                method,
                crate::with_ui_projection(method, params),
                String::new(),
            )
            .await
        } else {
            crate::backend::call_local_async(method, params).await
        }
    }

    pub(crate) async fn call_pane_rpc(
        self,
        method: &'static str,
        params: Value,
    ) -> anyhow::Result<Value> {
        self.call_in_window(method, params, self.project.get_untracked())
            .await
    }

    /// Mount with an explicit clock.
    pub fn with_clock(now_ms: impl Fn() -> u64 + 'static) -> Self {
        let initial_now = now_ms();
        let clock = stored(Box::new(now_ms) as Box<dyn Fn() -> u64>);
        let snapshot = signal(Snapshot::default());
        let local_tags = signal(BTreeSet::new());
        let project = signal(String::new());
        let card = signal(String::new());
        let prev_index = stored(Option::<Rc<crate::index::SnapshotIndex>>::None);
        let index = computed(move || {
            let next = snapshot.with(|s| {
                prev_index
                    .with(|prev| crate::index::SnapshotIndex::reuse_or_build(prev.as_ref(), s))
            });
            prev_index.replace(Some(Rc::clone(&next)));
            next
        });
        let card_status =
            computed(move || snapshot.with(|s| Rc::new(crate::index::build_card_status(s))));
        let link_lookup = computed(move || Rc::new(crate::index::LinkLookup::build(&index.get())));
        let known_tags = computed(move || {
            local_tags.with(|lt| Rc::new(crate::index::KnownTagsIndex::build(&index.get(), lt)))
        });
        let overview_rows = computed(move || {
            let at = clock.with(|now| now());
            snapshot.with(|s| Rc::new(canban_notifications::overview_at(s, at)))
        });
        let reminders = computed(move || snapshot.with(canban_notifications::reminders));
        let sound_items = computed(move || {
            snapshot.with(|s| {
                reminders.with(|r| canban_notifications::sound_items_with_reminders(s, r))
            })
        });
        let reminder_counts = computed(move || reminders.with(|r| canban_notifications::counts(r)));
        #[cfg(not(target_arch = "wasm32"))]
        let terminal_entries = computed(move || snapshot.with(crate::terminals::entries));
        let active_card = computed(move || {
            let cid = card.get();
            if cid.is_empty() {
                return None;
            }
            snapshot.with(|s| s.cards.iter().find(|c| c.id == cid).cloned())
        });
        let active_project = computed(move || {
            let pid = project.get();
            if pid.is_empty() {
                return None;
            }
            snapshot.with(|s| s.projects.iter().find(|p| p.id == pid).cloned())
        });
        let github_account = computed(move || snapshot.with(|s| s.github.clone()));
        let bots = computed(move || snapshot.with(|s| s.bots.clone()));
        let utility_clock = signal(initial_now / 1000);
        let local_cfg = crate::backend::config_for_host("local");
        let views = SnapshotDerivedViews {
            card_status,
            link_lookup,
            known_tags,
            overview_rows,
            sound_items,
            reminder_counts,
            active_card,
            active_project,
            github_account,
        };
        let terminals = TerminalUiState::new(
            #[cfg(not(target_arch = "wasm32"))]
            terminal_entries,
        );
        Self {
            owner: Owner::current(),
            #[cfg(not(target_arch = "wasm32"))]
            panes: crate::panes::Panes::new(),
            #[cfg(not(target_arch = "wasm32"))]
            pane_side: crate::panes::Side::Left,
            #[cfg(not(target_arch = "wasm32"))]
            files: crate::files::State::new(),
            host_hooks: UiHostHooks::new(),
            backend: stored(None),
            mobile_shell: stored(false),
            reconnect_epoch: signal(0),
            operation_error_transient: signal(false),
            github: crate::github::Browser::new(),
            chats: crate::chats::State::new(),
            insights: crate::insights::State::new(),
            #[cfg(not(target_arch = "wasm32"))]
            schedules: crate::schedules::State::new(),
            #[cfg(not(target_arch = "wasm32"))]
            workflows: crate::workflows::State::new(),
            review_state: crate::review::State::new(),
            #[cfg(not(target_arch = "wasm32"))]
            board_move: stored(None),
            draft_submit: CardDraftSubmitState::new(),
            app_update: UpdateUiState::new(),
            utility_bar: UtilityBarState::new(),
            #[cfg(not(target_arch = "wasm32"))]
            agent_popover: crate::components::agent_popover::AgentPopoverState::new(),
            overlays: OverlaySignals::new(),
            usage: signal(json!({"readings":[]})),
            usage_loading: signal(false),
            terminal_selection: signal(String::new()),
            terminal_tabs: signal(Vec::new()),
            terminals,
            operation_error: signal(String::new()),
            backend_notice: signal(String::new()),
            #[cfg(not(target_arch = "wasm32"))]
            history: signal(crate::navigation::History::default()),
            card_standalone: signal(false),
            card_tab: signal(String::new()),
            snapshot,
            snapshot_ready: signal(false),
            index,
            views,
            reminders,
            bots,
            notifications: NotificationSyncState::new(),
            pending_remote_project: stored(None),
            search_query: signal(String::new()),
            local_tags,
            caches: UiCaches::new(),
            overview: OverviewState::new(),
            dwell: stored(Default::default()),
            card_event: signal(None),
            runtimes: signal(ordered_enabled_runtimes(
                &local_cfg.runtimes,
                &local_cfg.default_agent,
            )),
            all_runtimes: signal(local_cfg.runtimes.clone()),
            onboarded: signal(local_cfg.onboarded),
            catalog_sync: AgentCatalogSync::new(),
            scheduler_prefs: HostSchedulerPrefs::from_config(&local_cfg),
            project,
            archive: ArchiveViewState::new(),
            card,
            card_view: None,
            request: signal(String::new()),
            page: signal("chats".into()),
            settings_section: signal(String::new()),
            status: signal(String::new()),
            toast: signal(String::new()),
            toast_epoch: signal(0),
            pending: signal(false),
            sync_state: RefreshCommandState::new(),
            merging_cards: signal(BTreeSet::new()),
            runtime_clock: signal(initial_now),
            clock,
            utility_clock,
            refreshing: signal(false),
            snapshot_epoch: signal(0),
            timelines: CardTimelineCache::new(),
            optimistic: OptimisticProjectionState::new(),
            in_flight_count: signal(0),
            output_review: OutputReviewState::new(),
            review: signal(None),
            drafts: stored(crate::drafts::persistence::initial()),
            window_size: signal((0.0, 0.0)),
            narrow: signal(false),
            layout: PaneLayoutState::new(),
            card_terminal_focused: signal(false),
            hosts: signal(crate::host_summaries()),
            host_previews: HostPreviewState::new(),
            settings_host: signal("local".into()),
            new_project_host: signal(None),
            new_project_return_page: signal(None),
            fonts: FontCatalogState::new(),
            diagnostics_ui: DiagnosticsUiState::new(),
        }
    }

    /// Give the second pane its own navigation, selection and presentation.
    /// Snapshot, shared caches, command receipts and the backend stay window-owned.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn make_right_pane(self) -> Self {
        let project = signal(String::new());
        let card = signal(String::new());
        let snapshot = self.snapshot;
        Self {
            pane_side: crate::panes::Side::Right,
            files: self.files.for_pane(),
            project,
            card,
            views: self.views.for_pane(snapshot, project, card),
            github: crate::github::Browser::new(),
            chats: self.chats.for_pane(),
            insights: crate::insights::State::new(),
            schedules: crate::schedules::State::new(),
            workflows: crate::workflows::State::new(),
            review_state: crate::review::State::new(),
            page: signal("chats".into()),
            history: signal(Default::default()),
            draft_submit: self.draft_submit.for_pane(),
            terminal_selection: signal(String::new()),
            terminal_tabs: signal(Vec::new()),
            terminals: self.terminals.for_pane(),
            card_standalone: signal(false),
            card_tab: signal(String::new()),
            card_event: signal(None),
            request: signal(String::new()),
            overlays: self.overlays.for_pane(),
            search_query: signal(String::new()),
            archive: self.archive.for_pane(),
            settings_section: signal(String::new()),
            settings_host: signal("local".into()),
            new_project_host: signal(None),
            new_project_return_page: signal(None),
            output_review: OutputReviewState::new(),
            review: signal(None),
            window_size: signal((0., 0.)),
            narrow: signal(false),
            layout: PaneLayoutState::new(),
            card_terminal_focused: signal(false),
            runtimes: signal(self.runtimes.get_untracked()),
            all_runtimes: signal(self.all_runtimes.get_untracked()),
            scheduler_prefs: self.scheduler_prefs.for_pane(),
            onboarded: signal(self.onboarded.get_untracked()),
            ..self
        }
    }
    pub fn location(self) -> Location {
        Location {
            new_draft: if self.page.get_untracked() == "new-card" {
                self.draft_submit.new_draft.get_untracked()
            } else {
                String::new()
            },
            page: self.page.get_untracked(),
            project: self.project.get_untracked(),
            card: self.card.get_untracked(),
            request: self.request.get_untracked(),
            terminal: String::new(),
            card_tab: if self.page.get_untracked() == "card" {
                self.card_tab.get_untracked()
            } else {
                String::new()
            },
            repository: if self.page.get_untracked() == "review" {
                self.review_state.repository.get_untracked()
            } else {
                None
            },
            standalone: self.card_standalone.get_untracked(),
            terminal_card: String::new(),
        }
    }
    pub fn apply_hosts(self, summaries: Vec<HostSummary>) {
        let prev = self.hosts.get_untracked();
        if prev == summaries {
            return;
        }
        let mut next_epochs = self.host_previews.connect_epochs.get_untracked();
        let to_bump = apply_host_summaries(&prev, &summaries, &mut next_epochs);
        if !to_bump.is_empty() {
            self.host_previews.connect_epochs.set(next_epochs);
            #[cfg(feature = "native-client")]
            for hid in to_bump {
                canban_terminal::evict_idle_host_sessions(&hid);
            }
        }
        self.hosts.set(summaries);
    }
    pub(crate) fn restore_active_surface_focus(self) {
        #[cfg(not(target_arch = "wasm32"))]
        let focused = self.focused_pane();
        #[cfg(target_arch = "wasm32")]
        let focused = self;
        match focused.page.get_untracked().as_str() {
            "chats" => {
                #[cfg(not(target_arch = "wasm32"))]
                if focused.files.sidebar_focused.get_untracked() {
                    return;
                }
                focused
                    .chats
                    .composer_focus
                    .update(|n| *n = n.wrapping_add(1));
            }
            "card" | "new" => {
                focused
                    .draft_submit
                    .editor_focus
                    .update(|n| *n = n.wrapping_add(1));
            }
            _ => {}
        }
    }
    pub fn terminal_card(self, card: String, terminal: Option<String>) {
        batch(move || {
            self.open_card_with_terminal(card, terminal);
            self.card_standalone.set(true);
        });
    }
    pub fn show_search(self, projects: bool) {
        batch(move || {
            #[cfg(not(target_arch = "wasm32"))]
            self.files.leave_picker();
            self.utility_bar.popup.set(String::new());
            #[cfg(not(target_arch = "wasm32"))]
            self.agent_popover.close();
            self.search_query.set(String::new());
            self.overlays.project_picker.set(projects);
            self.overlays.quick_open.set(true);
        });
    }
    pub fn open_tag_search(self, raw_tag: &str) {
        let Some(tag) = canban_types::normalize_tag(raw_tag) else {
            return;
        };
        batch(move || {
            self.utility_bar.popup.set(String::new());
            #[cfg(not(target_arch = "wasm32"))]
            self.agent_popover.close();
            self.overlays.project_picker.set(false);
            self.search_query.set(format!("#{tag}"));
            self.overlays.quick_open.set(true);
        });
    }
    pub fn select_project(self, id: String) {
        let previous = self.project.get_untracked();
        self.caches.recent_destinations.with(|ids| {
            for project in [previous, id.clone()] {
                if !project.is_empty() {
                    let key = format!("project:{project}");
                    ids.retain(|id| id != &key);
                    ids.insert(0, key);
                }
            }
            ids.truncate(32);
        });
        batch(move || {
            self.project.set(id);
            self.card.set(String::new());
            self.navigate("board");
        });
        self.prefetch_active_reports();
    }
    pub(crate) fn with_card_view(self, id: Signal<String>, card: Memo<Option<Card>>) -> Self {
        Self {
            card_view: Some(CardViewMount { id, card }),
            ..self
        }
    }

    pub fn card_id(self) -> String {
        self.card_view
            .and_then(|view| view.id.try_get())
            .unwrap_or_else(|| self.card.get())
    }
    pub fn current_card(self) -> Option<Card> {
        if let Some(view) = self.card_view {
            return view.card.try_get().flatten();
        }
        self.views.active_card.get()
    }
    pub fn current_project(self) -> Option<Project> {
        self.views.active_project.get()
    }
    pub fn parse_markdown_cached(self, source: &str) -> nsh_base::text_view::Document {
        if source.len() <= MAX_CACHED_MARKDOWN_BYTES {
            if let Some(doc) = self
                .caches
                .parsed_markdown
                .with(|cache| cache.get(source).cloned())
            {
                return doc;
            }
            let doc = nsh_base::text_view::Parser::new().markdown(source);
            self.caches
                .parsed_markdown
                .with(|cache| cache.insert(source.to_owned(), doc.clone()));
            return doc;
        }
        nsh_base::text_view::Parser::new().markdown(source)
    }
    pub fn render_mermaid_cached(
        self,
        source: &str,
        theme: &canban_themes::Theme,
    ) -> Option<canban_ui_kit::mermaid::RenderedMermaid> {
        if source.len() > canban_ui_kit::mermaid::MAX_MERMAID_SOURCE_BYTES {
            return None;
        }
        let key = (source.to_owned(), theme.id);
        if let Some(hit) = self
            .caches
            .mermaid_diagrams
            .with(|cache| cache.get(&key).cloned())
        {
            return hit;
        }
        let rendered = canban_ui_kit::mermaid::render_mermaid_svg(source, theme);
        self.caches
            .mermaid_diagrams
            .with(|cache| cache.insert(key, rendered.clone()));
        rendered
    }
    pub fn cached_report_body(self, card_id: &str, path: &str, min_version: u64) -> Option<String> {
        let key = (card_id.to_owned(), path.to_owned());
        self.caches.report_bodies.with(|cache| {
            cache
                .get(&key)
                .filter(|entry| entry.version >= min_version)
                .map(|entry| entry.body.clone())
        })
    }
    pub fn store_report_body(self, card_id: String, path: String, version: u64, body: String) {
        self.caches
            .report_bodies
            .with(|cache| cache.insert((card_id, path), CachedReportBody { version, body }));
    }
    pub fn prefetch_active_reports(self) {
        if !self.is_backend_connected() {
            return;
        }
        let project = self.project.get_untracked();
        let pending_keys = self.snapshot.with_untracked(|s| {
            self.index.with_untracked(|idx| {
                let mut candidates: Vec<(u64, String, String, u64)> = Vec::new();
                for report in &s.reports {
                    let Some(path) = report.path.as_deref() else {
                        continue;
                    };
                    let Some(card) = idx.cards.get(&report.card_id) else {
                        continue;
                    };
                    if !card.active() || (!project.is_empty() && card.project_id != project) {
                        continue;
                    }
                    candidates.push((
                        report.created_at,
                        card.id.clone(),
                        path.to_owned(),
                        report.created_at,
                    ));
                }
                candidates.sort_by_key(|(created_at, _, _, _)| std::cmp::Reverse(*created_at));
                let mut selected = Vec::new();
                let mut seen = BTreeSet::new();
                for (_, cid, path, ver) in candidates {
                    if selected.len() >= PREFETCH_REPORT_BATCH_LIMIT {
                        break;
                    }
                    let key = (cid, path);
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    let already_cached = self
                        .caches
                        .report_bodies
                        .with(|cache| cache.peek(&key).is_some_and(|entry| entry.version >= ver));
                    if already_cached {
                        continue;
                    }
                    let newly_inflight = self
                        .caches
                        .report_inflight
                        .with(|set| set.insert(key.clone()));
                    if newly_inflight {
                        selected.push((key.0, key.1, ver));
                    }
                }
                selected
            })
        });
        if pending_keys.is_empty() {
            return;
        }
        self.spawn(async move {
            let mut items = Vec::with_capacity(pending_keys.len());
            for (cid, path, ver) in pending_keys {
                let res = self
                    .call_routed_async("resource.read", json!({"card_id": cid, "path": path}), None)
                    .await;
                let body = res
                    .ok()
                    .and_then(|v| v["body"].as_str().or(v["text"].as_str()).map(str::to_owned));
                items.push((cid, path, ver, body));
            }
            if true {
                for (cid, path, ver, body) in items {
                    self.caches.report_inflight.with(|set| {
                        set.remove(&(cid.clone(), path.clone()));
                    });
                    if let Some(text) = body {
                        self.store_report_body(cid, path, ver, text);
                    }
                }
            }
        });
    }
    pub fn open_card(self, id: String) {
        let project = self
            .index
            .with_untracked(|idx| idx.cards.get(&id).map(|c| c.project_id.clone()));
        #[cfg(not(target_arch = "wasm32"))]
        let default_tab = {
            let recent = self.terminals.recent.with(|m| m.get(&id).cloned());
            untracked(|| {
                crate::terminals::default_card_terminal_for_ui(self, &id, recent.as_deref())
            })
            .unwrap_or_default()
        };
        #[cfg(target_arch = "wasm32")]
        let default_tab = String::new();
        if !default_tab.is_empty() {
            self.terminals.recent.with(|m| {
                m.insert(id.clone(), default_tab.clone());
            });
        }
        let timeline_id = id.clone();
        batch(move || {
            #[cfg(not(target_arch = "wasm32"))]
            self.agent_popover.close();
            if self.card.get_untracked() != id {
                self.overlays.editing_comment.set(None);
                self.overlays.deleting_comment.set(None);
            }
            self.request.set(String::new());
            self.card_event.set(None);
            self.card_terminal_focused.set(false);
            self.card_standalone.set(
                matches!(
                    self.page.get_untracked().as_str(),
                    "overview" | "inbox" | "insights"
                ) || self.card_standalone.get_untracked()
                    && matches!(self.page.get_untracked().as_str(), "card" | "review"),
            );
            self.review.set(None);
            self.output_review
                .review_request
                .set(self.output_review.review_request.get_untracked() + 1);
            if let Some(project) = project {
                self.project.set(project);
            }
            self.card_tab.set(default_tab);
            self.card.set(id);
            self.layout.expanded.set(false);
            self.layout.focused_card.set(false);
            self.output_review.output.set(String::new());
            self.output_review.output_observed_at.set(None);
            self.output_review
                .output_request
                .set(self.output_review.output_request.get_untracked() + 1);
            self.page.set("card".into());
        });
        self.ensure_card_timeline(timeline_id);
    }

    pub fn card_timeline_events(self, card_id: &str) -> Rc<Vec<Event>> {
        self.timelines.entries.with(|timelines| {
            Rc::new(
                timelines
                    .get(card_id)
                    .map(|state| state.events.clone())
                    .unwrap_or_default(),
            )
        })
    }

    pub fn card_timeline_state(self, card_id: &str) -> CardTimelineState {
        self.timelines
            .entries
            .with(|timelines| timelines.get(card_id).cloned().unwrap_or_default())
    }

    fn touch_card_timeline_lru(self, card_id: &str) {
        self.timelines.lru.with(|lru| {
            if let Some(pos) = lru.iter().position(|id| id == card_id) {
                lru.remove(pos);
            }
            lru.push(card_id.to_owned());
        });
    }

    fn touch_and_evict_card_timelines(
        self,
        timelines: &mut BTreeMap<String, CardTimelineState>,
        card_id: &str,
    ) {
        let pinned = self.card.get_untracked();
        self.timelines.lru.with(|lru| {
            if let Some(pos) = lru.iter().position(|id| id == card_id) {
                lru.remove(pos);
            }
            lru.push(card_id.to_owned());
            lru.retain(|id| timelines.contains_key(id));
            while timelines.len() > DESKTOP_CARD_TIMELINE_MAX_ENTRIES {
                let can_evict = |id: &str| {
                    id != pinned.as_str()
                        && id != card_id
                        && timelines
                            .get(id)
                            .is_some_and(|st| !st.loading && !st.loading_older)
                };
                let evict_idx = lru.iter().position(|id| can_evict(id));
                if let Some(idx) = evict_idx {
                    let evict_id = lru.remove(idx);
                    timelines.remove(&evict_id);
                } else {
                    let fallback = timelines.keys().find(|id| can_evict(id.as_str())).cloned();
                    if let Some(evict_id) = fallback {
                        timelines.remove(&evict_id);
                    } else {
                        break;
                    }
                }
            }
        });
    }

    pub fn overlay_card_timeline_writes(self, card_id: &str) {
        if card_id.is_empty() {
            return;
        }
        self.optimistic.projection.with(|proj| {
            let writes = proj.committed();
            self.timelines.entries.update(|timelines| {
                let entry = timelines.entry(card_id.to_owned()).or_default();
                writes.overlay_card_events(card_id, &mut entry.events);
                cap_card_timeline_events(entry);
                if let Some(first) = entry.events.first() {
                    entry.oldest_seq = Some(
                        entry
                            .oldest_seq
                            .map_or(first.sequence, |old| old.min(first.sequence)),
                    );
                }
                self.touch_and_evict_card_timelines(timelines, card_id);
            });
        });
    }

    pub fn ensure_card_timeline(self, card_id: String) {
        if card_id.is_empty() || !self.has_rpc_dispatcher() {
            return;
        }
        let existing = self
            .timelines
            .entries
            .with_untracked(|m| m.get(&card_id).cloned())
            .unwrap_or_default();
        if existing.loading {
            self.touch_card_timeline_lru(&card_id);
            return;
        }
        let project_id = self
            .index
            .with_untracked(|idx| idx.cards.get(&card_id).map(|c| c.project_id.clone()));
        if !existing.initialized {
            let raw_params = json!({"card_id": card_id, "tail": true, "limit": 200});
            let projected_params = crate::with_ui_projection("timeline.list", raw_params.clone());
            let cached_val = self
                .cached_read("timeline.list", &projected_params)
                .or_else(|| self.cached_read("timeline.list", &raw_params));
            let hydrated_from_cache = if let Some(val) = cached_val {
                let parsed = parse_timeline_page(&val);
                self.optimistic.projection.with(|proj| {
                    proj.reconcile_card_timeline(|writes| {
                        self.timelines.entries.update(|m| {
                            let state = m.entry(card_id.clone()).or_default();
                            apply_tail_page(
                                state,
                                parsed.events,
                                parsed.highwater,
                                parsed.has_more_before,
                                parsed.oldest_sequence,
                                writes,
                                &card_id,
                            );
                            self.touch_and_evict_card_timelines(m, &card_id);
                        });
                    });
                });
                if let Some(target_seq) = self.card_event.get_untracked() {
                    let needs_around = self.timelines.entries.with_untracked(|m| {
                        m.get(&card_id).is_some_and(|st| {
                            st.oldest_seq.is_some_and(|oldest| target_seq < oldest)
                                && !st.loading_older
                        })
                    });
                    if needs_around {
                        self.load_card_timeline_around(card_id.clone(), target_seq);
                    }
                }
                true
            } else {
                false
            };

            if hydrated_from_cache {
                let host_offline = self
                    .snapshot
                    .with_untracked(|s| s.is_host_offline(s.card_host(&card_id)));
                #[cfg(target_arch = "wasm32")]
                let is_online = crate::backend_web::is_online() && !host_offline;
                #[cfg(not(target_arch = "wasm32"))]
                let is_online = !host_offline;
                if !is_online {
                    return;
                }
            } else {
                self.timelines.entries.update(|m| {
                    m.entry(card_id.clone()).or_default().loading = true;
                    self.touch_and_evict_card_timelines(m, &card_id);
                });
            }

            let cid = card_id.clone();
            self.spawn(async move {
                let cid_call = cid.clone();
                let res = self
                    .call_routed_async(
                        "timeline.list",
                        json!({"card_id": cid_call, "tail": true, "limit": 200}),
                        project_id.as_deref(),
                    )
                    .await;
                match res {
                    Ok(val) => {
                        let parsed = parse_timeline_page(&val);
                        self.optimistic.projection.with(|proj| {
                            proj.reconcile_card_timeline(|writes| {
                                self.timelines.entries.update(|m| {
                                    let state = m.entry(cid.clone()).or_default();
                                    apply_tail_page(
                                        state,
                                        parsed.events,
                                        parsed.highwater,
                                        parsed.has_more_before,
                                        parsed.oldest_sequence,
                                        writes,
                                        &cid,
                                    );
                                    self.touch_and_evict_card_timelines(m, &cid);
                                });
                            });
                        });
                        if let Some(target_seq) = self.card_event.get_untracked() {
                            let needs_around = self.timelines.entries.with_untracked(|m| {
                                m.get(&cid).is_some_and(|st| {
                                    st.oldest_seq.is_some_and(|oldest| target_seq < oldest)
                                        && !st.loading_older
                                })
                            });
                            if needs_around {
                                self.load_card_timeline_around(cid, target_seq);
                            }
                        }
                    }
                    _ => {
                        self.timelines.entries.update(|m| {
                            if let Some(st) = m.get_mut(&cid) {
                                st.loading = false;
                            }
                        });
                    }
                }
            });
            return;
        }

        self.touch_card_timeline_lru(&card_id);
        let snapshot_last_seq = self
            .index
            .with_untracked(|idx| idx.last_event_by_card.get(&card_id).copied().unwrap_or(0));
        if snapshot_last_seq > existing.highwater {
            let after_seq = existing.highwater;
            self.timelines.entries.update(|m| {
                m.entry(card_id.clone()).or_default().loading = true;
                self.touch_and_evict_card_timelines(m, &card_id);
            });
            let cid = card_id.clone();
            self.spawn(async move {
                let cid_call = cid.clone();
                let res = self
                    .call_routed_async(
                        "timeline.list",
                        json!({"card_id": cid_call, "after_sequence": after_seq, "limit": 200}),
                        project_id.as_deref(),
                    )
                    .await;
                match res {
                    Ok(val) => {
                        let parsed = parse_timeline_page(&val);
                        self.optimistic.projection.with(|proj| {
                            proj.reconcile_card_timeline(|writes| {
                                self.timelines.entries.update(|m| {
                                    let state = m.entry(cid.clone()).or_default();
                                    apply_incremental_page(
                                        state,
                                        parsed.events,
                                        parsed.highwater,
                                        writes,
                                        &cid,
                                    );
                                    self.touch_and_evict_card_timelines(m, &cid);
                                });
                            });
                        });
                    }
                    _ => {
                        self.timelines.entries.update(|m| {
                            if let Some(st) = m.get_mut(&cid) {
                                st.loading = false;
                            }
                        });
                    }
                }
            });
        }

        if let Some(target_seq) = self.card_event.get_untracked()
            && existing
                .oldest_seq
                .is_some_and(|oldest| target_seq < oldest)
            && !existing.loading_older
        {
            self.load_card_timeline_around(card_id, target_seq);
        }
    }

    pub fn load_older_card_timeline(self, card_id: String) {
        if card_id.is_empty() || !self.is_backend_connected() {
            return;
        }
        let existing = self
            .timelines
            .entries
            .with_untracked(|m| m.get(&card_id).cloned())
            .unwrap_or_default();
        let Some(before_seq) = existing.oldest_seq else {
            return;
        };
        if !existing.has_more_before || existing.loading_older {
            return;
        }
        let project_id = self
            .index
            .with_untracked(|idx| idx.cards.get(&card_id).map(|c| c.project_id.clone()));
        self.timelines.entries.update(|m| {
            m.entry(card_id.clone()).or_default().loading_older = true;
            self.touch_and_evict_card_timelines(m, &card_id);
        });
        let cid = card_id.clone();
        self.spawn(async move {
            let cid_call = cid.clone();
            let res = self
                .call_routed_async(
                    "timeline.list",
                    json!({"card_id": cid_call, "before_sequence": before_seq, "limit": 200}),
                    project_id.as_deref(),
                )
                .await;
            match res {
                Ok(val) => {
                    let parsed = parse_timeline_page(&val);
                    self.optimistic.projection.with(|proj| {
                        proj.reconcile_card_timeline(|writes| {
                            self.timelines.entries.update(|m| {
                                let state = m.entry(cid.clone()).or_default();
                                apply_older_page(
                                    state,
                                    parsed.events,
                                    parsed.has_more_before,
                                    parsed.oldest_sequence,
                                    writes,
                                    &cid,
                                );
                                self.touch_and_evict_card_timelines(m, &cid);
                            });
                        });
                    });
                }
                _ => {
                    self.timelines.entries.update(|m| {
                        if let Some(st) = m.get_mut(&cid) {
                            st.loading_older = false;
                        }
                    });
                }
            }
        });
    }

    pub fn load_card_timeline_around(self, card_id: String, target_seq: u64) {
        if card_id.is_empty() || !self.is_backend_connected() {
            return;
        }
        let existing = self
            .timelines
            .entries
            .with_untracked(|m| m.get(&card_id).cloned())
            .unwrap_or_default();
        if existing.loading_older {
            return;
        }
        let project_id = self
            .index
            .with_untracked(|idx| idx.cards.get(&card_id).map(|c| c.project_id.clone()));
        let after_seq = target_seq.saturating_sub(20);
        self.timelines.entries.update(|m| {
            m.entry(card_id.clone()).or_default().loading_older = true;
            self.touch_and_evict_card_timelines(m, &card_id);
        });
        let cid = card_id.clone();
        self.spawn(async move {
            let cid_call = cid.clone();
            let res = self
                .call_routed_async(
                    "timeline.list",
                    json!({"card_id": cid_call, "after_sequence": after_seq, "limit": 200}),
                    project_id.as_deref(),
                )
                .await;
            match res {
                Ok(val) => {
                    let parsed = parse_timeline_page(&val);
                    self.optimistic.projection.with(|proj| {
                        proj.reconcile_card_timeline(|writes| {
                            self.timelines.entries.update(|m| {
                                let state = m.entry(cid.clone()).or_default();
                                apply_around_page(
                                    state,
                                    parsed.events,
                                    parsed.has_more_before,
                                    writes,
                                    &cid,
                                );
                                self.touch_and_evict_card_timelines(m, &cid);
                            });
                        });
                    });
                }
                _ => {
                    self.timelines.entries.update(|m| {
                        if let Some(st) = m.get_mut(&cid) {
                            st.loading_older = false;
                        }
                    });
                }
            }
        });
    }
    pub fn open_card_with_terminal(self, card_id: String, conversation: Option<String>) {
        if let Some(conv) = &conversation {
            self.terminals.recent.with(|recent| {
                recent.insert(card_id.clone(), conv.clone());
            });
            self.terminal_tabs.update(|tabs| {
                if !tabs.contains(conv) {
                    tabs.push(conv.clone());
                }
            });
        }
        let open_existing = batch(|| {
            self.open_card(card_id.clone());
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(ref conv) = conversation {
                let is_live =
                    untracked(|| crate::terminals::card_live_entries_for_ui(self, &card_id))
                        .iter()
                        .any(|e| &e.saved.id == conv);
                if is_live {
                    self.card_tab.set(conv.clone());
                }
            }
            let tab = self.card_tab.get_untracked();
            #[cfg(not(target_arch = "wasm32"))]
            if !tab.is_empty() {
                crate::terminals::open_shell_in_workbench(self, tab);
                return true;
            }
            !tab.is_empty()
        });
        #[cfg(not(target_arch = "wasm32"))]
        {
            if open_existing {
                return;
            }
            if let Some(c) = self
                .index
                .with_untracked(|idx| idx.cards.get(&card_id).cloned())
                .filter(|c| c.archived_at.is_none())
            {
                crate::terminals::create_in_card(self, c.project_id, c.id, false);
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = open_existing;
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn back(self) {
        crate::navigation::go(self, false);
    }
    pub fn is_method_pending(self, method: &'static str) -> bool {
        self.sync_state.pending_methods.with(|s| s.contains(method))
    }
    pub fn is_creating_conversation(self, project_id: &str) -> bool {
        crate::chats::state::is_creating_conversation(self, project_id)
    }
    pub fn creating_conversation_scopes(self) -> BTreeSet<String> {
        crate::chats::state::creating_conversation_scopes(self)
    }
    pub fn notify(self, message: impl Into<String>) {
        let Some(prev) = untracked(|| self.toast_epoch.try_get()) else {
            return;
        };
        let message = message.into();
        let _ = self.status.try_set(message.clone());
        if message.trim().is_empty() {
            let _ = self.toast.try_set(String::new());
            return;
        }
        let next = prev.wrapping_add(1);
        let _ = self.toast_epoch.try_set(next);
        let _ = self.toast.try_set(message);
        self.owner.run(|| {
            set_timeout(std::time::Duration::from_millis(2500), move || {
                if self.toast_epoch.try_get() == Some(next) {
                    let _ = self.toast.try_set(String::new());
                }
            });
        });
    }

    /// Surface an explicit user-visible failure notification: sets both the persistent
    /// error banner (`operation_error`) and an immediate toast so rolled-back optimistic
    /// actions never silently look like they succeeded.
    pub fn notify_error(self, message: impl Into<String>) {
        let message = message.into();
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(prev) = untracked(|| self.toast_epoch.try_get()) else {
            return;
        };
        self.set_operation_error(trimmed);
        let _ = self.status.try_set(trimmed.to_owned());
        let next = prev.wrapping_add(1);
        let _ = self.toast_epoch.try_set(next);
        let _ = self.toast.try_set(trimmed.to_owned());
        self.owner.run(|| {
            set_timeout(std::time::Duration::from_millis(4500), move || {
                if self.toast_epoch.try_get() == Some(next) {
                    let _ = self.toast.try_set(String::new());
                }
            });
        });
    }
}
/// Pure projection for `Ui::accept_runtime_state`: applies a lightweight runtime slice,
/// reconciles runtime reminders and terminal receipts, and returns `None` if the runtime
/// references an unknown Card or Project (signaling the caller to escalate to full `app.state`).
pub fn apply_runtime_state_to_snapshot(
    current: &Snapshot,
    runtime: RuntimeState,
    writes: &mut submission::CommittedWrites,
) -> Option<Snapshot> {
    apply_runtime_state_to_snapshot_at(current, runtime, writes, canban_types::now())
}

/// Deterministic clock-injected variant of [`apply_runtime_state_to_snapshot`].
pub fn apply_runtime_state_to_snapshot_at(
    current: &Snapshot,
    runtime: RuntimeState,
    writes: &mut submission::CommittedWrites,
    now_ms: u64,
) -> Option<Snapshot> {
    apply_runtime_state_to_snapshot_with_epoch(current, runtime, writes, now_ms, None)
}

fn apply_runtime_state_to_snapshot_with_epoch(
    current: &Snapshot,
    runtime: RuntimeState,
    writes: &mut submission::CommittedWrites,
    now_ms: u64,
    fetch_started_write_epoch: Option<u64>,
) -> Option<Snapshot> {
    let mut next = current.clone();
    if runtime_references_unknown_entity(&next, &runtime) {
        return None;
    }
    next.apply_runtime_state(runtime);
    canban_notifications::reconcile_runtime_reminders_at(&mut next, now_ms);
    writes.reconcile_runtime_at(&mut next, fetch_started_write_epoch);
    Some(next)
}

/// Pure projection for `Ui::apply_hosts`: bumps per-remote-host connect epochs strictly when a
/// remote host transitions to `Connected` or increments `reconnect_count`, returning bumped IDs.
pub fn apply_host_summaries(
    prev: &[HostSummary],
    summaries: &[HostSummary],
    epochs: &mut BTreeMap<String, u64>,
) -> Vec<String> {
    if prev == summaries {
        return Vec::new();
    }
    let mut to_bump = Vec::new();
    for h in summaries {
        if h.is_local || !h.connection.is_connected() {
            continue;
        }
        let reconnected = prev.iter().find(|old| old.id == h.id).is_none_or(|old| {
            !old.connection.is_connected() || old.reconnect_count != h.reconnect_count
        });
        if reconnected {
            to_bump.push(h.id.clone());
        }
    }
    for hid in &to_bump {
        let next = epochs.get(hid).copied().unwrap_or(0).saturating_add(1);
        epochs.insert(hid.clone(), next);
    }
    to_bump
}

fn runtime_references_unknown_entity(snapshot: &Snapshot, runtime: &RuntimeState) -> bool {
    let has_card = |cid: &str| snapshot.cards.iter().any(|c| c.id == cid);
    let has_project = |pid: &str| {
        canban_types::is_global_project_id(pid) || snapshot.projects.iter().any(|p| p.id == pid)
    };
    runtime.terminals.iter().any(|t| {
        t.agent.as_ref().is_some_and(|a| {
            !has_card(&a.card_id) || (!a.project_id.is_empty() && !has_project(&a.project_id))
        }) || t
            .origin_card_id
            .as_deref()
            .is_some_and(|cid| !has_card(cid))
    }) || runtime.terminal_contexts.iter().any(|ctx| {
        ctx.card_id.as_deref().is_some_and(|cid| !has_card(cid))
            || ctx
                .project_id
                .as_deref()
                .is_some_and(|pid| !has_project(pid))
    })
}

fn finish_refresh(ui: Ui) {
    ui.refreshing.set(false);
    let next = ui.sync_state.refresh_pending.get_untracked();
    ui.sync_state.refresh_pending.set(RefreshPending::None);
    match next {
        RefreshPending::Full => refresh(ui),
        RefreshPending::Runtime => refresh_runtime(ui),
        RefreshPending::None => {}
    }
}

pub(crate) fn refresh_from_pull(ui: Ui, feedback: Signal<bool>) {
    if feedback.get_untracked() {
        return;
    }
    feedback.set(true);
    ui.sync_state
        .pull_refresh_waiters
        .with(|waiters| waiters.push(feedback));
    refresh(ui);
}

fn finish_pull_refresh(waiters: Vec<Signal<bool>>) {
    batch(move || {
        for feedback in waiters {
            feedback.try_set(false);
        }
    });
}

fn on_refresh_recovered(ui: Ui) {
    let had_transient_error = untracked(|| {
        ui.operation_error_transient.try_get().unwrap_or(false)
            || ui
                .operation_error
                .try_get()
                .is_some_and(|msg| is_transient_connectivity_error(&msg))
    });
    let needs_recovery = ui
        .host_hooks
        .refresh_needs_recovery
        .try_with(|slot| std::mem::replace(slot, false))
        .unwrap_or(false);
    if had_transient_error {
        ui.clear_operation_error();
    }
    if had_transient_error || needs_recovery {
        ui.bump_reconnect_epoch();
    }
}

pub fn refresh(ui: Ui) {
    if ui.refreshing.get_untracked() {
        ui.sync_state.refresh_pending.set(RefreshPending::Full);
        return;
    }
    let waiters = ui.sync_state.pull_refresh_waiters.replace(Vec::new());
    if !ui.is_backend_connected() && !ui.has_snapshot_fetcher() {
        ui.status
            .set("Gallery preview: no AppServer connected".into());
        finish_pull_refresh(waiters);
        return;
    }
    ui.refreshing.set(true);
    ui.sync_state.refresh_pending.set(RefreshPending::None);
    let epoch = ui.snapshot_epoch.get_untracked();
    let fetch_write_epoch = ui.committed_write_epoch();
    let restore_project = ui.project.get_untracked().is_empty();
    let cfg_host = ui.effective_config_host();
    ui.spawn(async move {
        let result: Result<anyhow::Result<_>, &'static str> = Ok(async {
            let Some(snapshot) = ui.fetch_merged_snapshot_if_changed().await? else {
                return Ok::<_, anyhow::Error>(None);
            };
            let summaries = ui.resolved_host_summaries(&snapshot);
            let saved_project = if restore_project && ui.is_backend_connected() {
                ui.call_local_async("utilities.state", json!({}))
                    .await
                    .ok()
                    .and_then(|state| {
                        state["preferences"]["last_project"]
                            .as_str()
                            .map(str::to_owned)
                    })
            } else {
                None
            };
            Ok::<_, anyhow::Error>(Some((
                snapshot,
                ui.config_for_host(&cfg_host),
                summaries,
                saved_project,
            )))
        }
        .await);
        if ui.snapshot_epoch.get_untracked() != epoch {
            crate::backend::clear_snapshot_hash();
            ui.sync_state.pull_refresh_waiters
                .with(|pending| pending.extend(waiters));
            ui.refreshing.set(false);
            refresh(ui);
            return;
        }
        match result {
            Ok(Ok(None)) => {
                on_refresh_recovered(ui);
                let summaries = ui.host_summaries();
                if !summaries.is_empty() {
                    ui.apply_hosts(summaries);
                }
                let pending_resync = ui
                    .chats
                    .sync_cursors.pending_resync_hosts
                    .try_with(std::mem::take)
                    .unwrap_or_default();
                if !pending_resync.is_empty() {
                    ui.chats.sync_cursors.resync_epochs.update(|map| {
                        for hid in pending_resync {
                            let entry = map.entry(hid).or_insert(0);
                            *entry = entry.wrapping_add(1);
                        }
                    });
                }
            }
            Ok(Ok(Some((snapshot, config, summaries, saved_project)))) => {
                crate::backend::commit_snapshot_hash(snapshot.state_hash.clone());
                let _span = canban_profiler::Span::new("ui.apply");
                let Some(snapshot) = ui.apply_server_snapshot_at(snapshot, Some(fetch_write_epoch))
                else {
                    finish_pull_refresh(waiters);
                    finish_refresh(ui);
                    return;
                };
                if ui.notifications.resync.replace(false) {
                    ui.notifications.delivery
                        .with(|t| t.baseline(&canban_notifications::sound_items(&snapshot)));
                }
                let different = ui.snapshot.with_untracked(|old| old != &snapshot);
                batch(move || {
                    let cur_project = ui.project.get_untracked();
                    let restored_remote = if cur_project.is_empty() {
                        None
                    } else {
                        ui.pending_remote_project.with(|slot| {
                            crate::projects::selection::PendingRemoteRestore::resolve(
                                slot,
                                &cur_project,
                                &snapshot.projects,
                                &summaries,
                            )
                        })
                    };
                    ui.apply_config(&config);
                    if cur_project.is_empty() {
                        let restored = crate::projects::selection::restore(
                            &snapshot.projects,
                            saved_project.as_deref(),
                        );
                        ui.pending_remote_project.replace(
                            crate::projects::selection::PendingRemoteRestore::from_bootstrap_with_hosts(
                                &snapshot.projects,
                                saved_project.as_deref(),
                                restored.as_deref(),
                                &summaries,
                            ),
                        );
                        if let Some(id) = restored {
                            ui.project.set(id);
                        }
                    } else if let Some(restored_remote) = restored_remote {
                        ui.project.set(restored_remote);
                    } else if !snapshot.projects.iter().any(|p| p.id == cur_project) {
                        let next = crate::projects::selection::restore(
                            &snapshot.projects,
                            saved_project.as_deref(),
                        )
                        .unwrap_or_default();
                        ui.project.set(next);
                        ui.card.set(String::new());
                        ui.review.set(None);
                        ui.card_standalone.set(false);
                        if matches!(
                            ui.page.get_untracked().as_str(),
                            "card"
                                | "new-card"
                                | "project-location"
                                | "github-repository"
                                | "workflows"
                        ) {
                            ui.page.set("board".into());
                        }
                    }
                    if !summaries.is_empty() {
                        ui.apply_hosts(summaries);
                    }
                    if different {
                        ui.runtime_clock.set(ui.now_ms());
                        ui.snapshot.set(snapshot);
                    }
                    ui.snapshot_ready.set(true);
                    let pending_resync = ui
                        .chats
                        .sync_cursors.pending_resync_hosts
                        .try_with(std::mem::take)
                        .unwrap_or_default();
                    if !pending_resync.is_empty() {
                        ui.chats.sync_cursors.resync_epochs.update(|map| {
                            for hid in pending_resync {
                                let entry = map.entry(hid).or_insert(0);
                                *entry = entry.wrapping_add(1);
                            }
                        });
                    }
                    on_refresh_recovered(ui);
                });
                if different {
                    ui.prefetch_active_reports();
                    let open_card = ui.card.get_untracked();
                    if !open_card.is_empty() {
                        ui.ensure_card_timeline(open_card);
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Some(other) = ui.other_visible_pane() {
                        let other_card = other.card.get_untracked();
                        if !other_card.is_empty() {
                            other.ensure_card_timeline(other_card);
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                let msg = format!("Could not refresh: {e:#}");
                if is_transient_connectivity_error(&msg) {
                    let _ = ui.host_hooks.refresh_needs_recovery.try_with(|slot| *slot = true);
                } else {
                    ui.set_operation_error(msg);
                }
            }
            Err(e) => {
                let msg = format!("Refresh worker: {e}");
                if is_transient_connectivity_error(&msg) {
                    let _ = ui.host_hooks.refresh_needs_recovery.try_with(|slot| *slot = true);
                } else {
                    ui.set_operation_error(msg);
                }
            }
        }
        finish_pull_refresh(waiters);
        finish_refresh(ui);
    });
}

pub fn refresh_runtime(ui: Ui) {
    if !ui.snapshot_ready.get_untracked() {
        refresh(ui);
        return;
    }
    if ui.refreshing.get_untracked() {
        ui.sync_state.refresh_pending.update(|pending| {
            if *pending == RefreshPending::None {
                *pending = RefreshPending::Runtime;
            }
        });
        return;
    }
    if !ui.is_backend_connected() {
        return;
    }
    ui.refreshing.set(true);
    ui.sync_state.refresh_pending.set(RefreshPending::None);
    let epoch = ui.snapshot_epoch.get_untracked();
    let fetch_write_epoch = ui.committed_write_epoch();
    ui.spawn(async move {
        let result: Result<anyhow::Result<Option<RuntimeState>>, &'static str> =
            Ok(ui.merged_runtime_state_async().await);
        if ui.snapshot_epoch.get_untracked() != epoch {
            ui.sync_state.refresh_pending.update(|pending| {
                if *pending == RefreshPending::None {
                    *pending = RefreshPending::Runtime;
                }
            });
            finish_refresh(ui);
            return;
        }
        match result {
            Ok(Ok(Some(runtime))) => {
                on_refresh_recovered(ui);
                if !ui.accept_runtime_state_at(runtime, Some(fetch_write_epoch)) {
                    ui.sync_state.refresh_pending.set(RefreshPending::Full);
                }
            }
            Ok(Ok(None)) => {
                ui.sync_state.refresh_pending.set(RefreshPending::Full);
            }
            Ok(Err(e)) => {
                let msg = format!("{e:#}");
                if is_transient_connectivity_error(&msg) {
                    let _ = ui
                        .host_hooks
                        .refresh_needs_recovery
                        .try_with(|slot| *slot = true);
                } else {
                    ui.sync_state.refresh_pending.set(RefreshPending::Full);
                }
            }
            Err(e) => {
                let msg = format!("Runtime refresh worker: {e}");
                if is_transient_connectivity_error(&msg) {
                    let _ = ui
                        .host_hooks
                        .refresh_needs_recovery
                        .try_with(|slot| *slot = true);
                } else {
                    ui.set_operation_error(msg);
                }
            }
        }
        finish_refresh(ui);
    });
}

/// Returns `true` when an RPC receipt represents a true offline-queued mutation rather than an
/// online optimistic-first (`optimistic_online: true`) enqueue that is flushing immediately.
pub fn is_true_offline_queued(val: &Value) -> bool {
    val.get("offline_queued").and_then(Value::as_bool) == Some(true)
        && val.get("optimistic_online").and_then(Value::as_bool) != Some(true)
}

impl Ui {
    fn resolved_host_summaries(self, snapshot: &Snapshot) -> Vec<HostSummary> {
        let live = self.host_summaries();
        if !live.is_empty() {
            live
        } else {
            snapshot_summaries(snapshot)
        }
    }
}

fn snapshot_summaries(snapshot: &Snapshot) -> Vec<HostSummary> {
    snapshot.client.sorted_host_summaries()
}
pub fn dispatch(ui: Ui, method: &'static str, params: Value) {
    dispatch_then(ui, method, params, |_| {});
}
pub fn dispatch_then(
    ui: Ui,
    method: &'static str,
    params: Value,
    after: impl FnOnce(Value) + 'static,
) {
    dispatch_complete(ui, method, params, move |result| {
        if let Ok(value) = result {
            after(value);
        }
    });
}
pub fn dispatch_complete(
    ui: Ui,
    method: &'static str,
    params: Value,
    after: impl FnOnce(Result<Value, String>) + 'static,
) {
    dispatch_complete_inner(ui, method, params, true, after);
}

/// Dispatch an RPC without acquiring the global per-method lock in `ui.sync_state.pending_methods`.
/// Callers must enforce their own per-scope deduplication.
pub fn dispatch_complete_concurrent(
    ui: Ui,
    method: &'static str,
    params: Value,
    after: impl FnOnce(Result<Value, String>) + 'static,
) {
    dispatch_complete_inner(ui, method, params, false, after);
}

struct DispatchLockGuard {
    ui: Ui,
    method: &'static str,
    lock_method: bool,
    merging_card: Option<String>,
    released: bool,
}

impl DispatchLockGuard {
    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if self.lock_method {
            if let Some(mut methods) = self.ui.sync_state.pending_methods.try_get() {
                methods.remove(self.method);
                let _ = self.ui.sync_state.pending_methods.try_set(methods);
            }
        } else {
            let _ = self
                .ui
                .sync_state
                .pending_concurrent
                .try_with(|n| *n = n.saturating_sub(1));
        }
        if let Some(ref cid) = self.merging_card
            && let Some(mut ids) = self.ui.merging_cards.try_get()
        {
            ids.remove(cid);
            let _ = self.ui.merging_cards.try_set(ids);
        }
        let still_pending = self
            .ui
            .sync_state
            .pending_methods
            .try_get()
            .is_some_and(|s| !s.is_empty())
            || self
                .ui
                .sync_state
                .pending_concurrent
                .try_with(|n| *n > 0)
                .unwrap_or(false);
        let _ = self.ui.pending.try_set(still_pending);
    }
}

impl Drop for DispatchLockGuard {
    fn drop(&mut self) {
        if reactive_runtime_entered() {
            self.release();
        }
    }
}

fn dispatch_complete_inner(
    ui: Ui,
    method: &'static str,
    mut params: Value,
    lock_method: bool,
    after: impl FnOnce(Result<Value, String>) + 'static,
) {
    if lock_method
        && ui
            .sync_state
            .pending_methods
            .with_untracked(|s| s.contains(method))
    {
        after(Err("This operation is already in progress".into()));
        return;
    }
    if !ui.has_rpc_dispatcher() {
        after(Err("Gallery preview: no AppServer connected".into()));
        return;
    }
    if lock_method {
        ui.sync_state.pending_methods.update(|s| {
            s.insert(method);
        });
    } else {
        ui.sync_state.pending_concurrent.with(|n| *n += 1);
    }
    let merging_card = matches!(
        method,
        "review.merge" | "github.pr.merge" | "workflow.deliver"
    )
    .then(|| params["card_id"].as_str().map(str::to_owned))
    .flatten();
    if let Some(ref cid) = merging_card {
        ui.merging_cards.update(|ids| {
            ids.insert(cid.clone());
        });
    }
    let lock_guard = DispatchLockGuard {
        ui,
        method,
        lock_method,
        merging_card,
        released: false,
    };
    ui.pending.set(true);
    ui.clear_operation_error();
    ui.status.set(format!("{method}…"));
    let rpc_dispatcher = ui.host_hooks.rpc_dispatcher.with(|rpc| rpc.clone());
    if params.get("request_key").is_none() {
        params["request_key"] = json!(
            rpc_dispatcher
                .as_ref()
                .map_or_else(id, |rpc| rpc.ids.next_id())
        );
    }
    if params.get("host_id").is_none()
        && matches!(
            method,
            "config.agents.save"
                | "config.reload"
                | "agent.setup"
                | "scheduler.configure"
                | "host.env.refresh"
                | "herdr.status"
                | "herdr.check"
                | "project.archived.list"
                | "project.restore"
        )
    {
        params["host_id"] = json!(ui.effective_config_host());
    }
    let is_terminal_env_save =
        method == "config.agents.save" && params["op"].as_str() == Some("set_terminal_env_mode");
    let source = ui.location();
    let active_project = ui.project.get_untracked();
    let target_host = ui.resolve_target_host(method, &params, Some(active_project.as_str()));
    let cfg_host = ui.effective_config_host();
    let config_only = submission::config_only(method);
    let immediate = submission::immediate(method);
    let skip_snapshot = immediate || config_only;
    #[cfg(not(target_arch = "wasm32"))]
    let terminal_launch = (method == "terminal.create").then(|| params.clone());
    let epoch = ui.snapshot_epoch.get_untracked();
    let has_snapshot_fetcher = ui.has_snapshot_fetcher();
    ui.spawn(async move {
        let mut lock_guard = lock_guard;
        type DispatchOutcome = Result<
            anyhow::Result<(
                Value,
                Option<u64>,
                Option<(Snapshot, Config)>,
                bool,
                bool,
                Option<u64>,
            )>,
            &'static str,
        >;
        let result: DispatchOutcome = if let Some(rpc) = rpc_dispatcher {
            let params = crate::with_ui_projection(method, params);
            Ok(async {
                let value = (rpc.dispatch)(method, params, active_project).await?;
                let remote_write_gen = ui.remote_write_gen(&target_host);
                let (refreshed, refresh_failed, refresh_transient, fetch_write_epoch) =
                    if skip_snapshot || !has_snapshot_fetcher {
                        (None, false, false, None)
                    } else {
                        let fetch_write_epoch = ui.committed_write_epoch();
                        match ui.fetch_merged_snapshot_if_changed().await {
                            Ok(Some(snapshot)) => (
                                Some((snapshot, ui.config_for_host(&cfg_host))),
                                false,
                                false,
                                Some(fetch_write_epoch),
                            ),
                            Ok(None) => (None, false, false, None),
                            Err(e) => {
                                let msg = format!("{e:#}");
                                (None, true, is_transient_connectivity_error(&msg), None)
                            }
                        }
                    };
                Ok::<_, anyhow::Error>((
                    value,
                    remote_write_gen,
                    refreshed,
                    refresh_failed,
                    refresh_transient,
                    fetch_write_epoch,
                ))
            }
            .await)
        } else {
            Ok(async {
                let value = ui
                    .call_routed_async(method, params, Some(active_project.as_str()))
                    .await?;
                let remote_write_gen = ui.remote_write_gen(&target_host);
                let optimistic_online = value["optimistic_online"] == true;
                let (refreshed, refresh_failed, refresh_transient, fetch_write_epoch) =
                    if skip_snapshot {
                        (None, false, false, None)
                    } else if optimistic_online {
                        #[cfg(target_arch = "wasm32")]
                        let projected = crate::backend_web::projected_snapshot()
                            .map(|snapshot| (snapshot, ui.config_for_host(&cfg_host)));
                        #[cfg(not(target_arch = "wasm32"))]
                        let projected = None;
                        (projected, false, false, None)
                    } else {
                        let fetch_write_epoch = ui.committed_write_epoch();
                        match ui.fetch_merged_snapshot_if_changed().await {
                            Ok(Some(snapshot)) => (
                                Some((snapshot, ui.config_for_host(&cfg_host))),
                                false,
                                false,
                                Some(fetch_write_epoch),
                            ),
                            Ok(None) => (None, false, false, None),
                            Err(e) => {
                                let msg = format!("{e:#}");
                                (None, true, is_transient_connectivity_error(&msg), None)
                            }
                        }
                    };
                Ok::<_, anyhow::Error>((
                    value,
                    remote_write_gen,
                    refreshed,
                    refresh_failed,
                    refresh_transient,
                    fetch_write_epoch,
                ))
            }
            .await)
        };
        lock_guard.release();
        match result {
            Ok(Ok((
                value,
                remote_write_gen,
                refreshed,
                refresh_failed,
                refresh_transient,
                fetch_write_epoch,
            ))) => {
                if refresh_transient {
                    let _ = ui.host_hooks.refresh_needs_recovery.try_with(|slot| *slot = true);
                }
                let stale = ui.snapshot_epoch.get_untracked() != epoch;
                if stale {
                    crate::backend::clear_snapshot_hash();
                }
                batch(|| {
                    if !config_only {
                        ui.snapshot_epoch.update(|v| *v += 1);
                        ui.optimistic.projection.with(|proj| {
                            proj.record_committed_write(
                                method,
                                &value,
                                &target_host,
                                remote_write_gen,
                            );
                        });
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Some(params) = terminal_launch.as_ref()
                        && let Ok(terminal) = serde_json::from_value(value.clone())
                        && let Some(hint) = ui.snapshot.with_untracked(|s| {
                            ui.terminals.entries.with_untracked(|rows| {
                                crate::terminals::location_hint(
                                    s,
                                    rows,
                                    params,
                                    &terminal,
                                    &target_host,
                                )
                            })
                        })
                    {
                        ui.optimistic.projection
                            .with(|proj| proj.record_terminal_hint(hint));
                    }
                    if config_only {
                        match method {
                            "config.agents.save" | "agent.setup" => {
                                if let Ok(cfg) = serde_json::from_value::<Config>(value.clone()) {
                                    ui.apply_config(&cfg);
                                }
                            }
                            "scheduler.configure" => {
                                if let Ok(settings) =
                                    serde_json::from_value::<SchedulerSettings>(value.clone())
                                {
                                    ui.scheduler_prefs.max_agents.set(settings.max_agents);
                                    ui.scheduler_prefs.idle_minutes.set(settings.idle_minutes);
                                    ui.scheduler_prefs
                                        .autopilot_card_cap
                                        .set(settings.autopilot_card_cap);
                                }
                            }
                            "utilities.configure" | "utilities.awake" => {
                                ui.utility_bar.epoch.update(|n| *n += 1);
                                ui.utility_bar.data.set(value.clone());
                            }
                            _ => {}
                        }
                    } else if let Some((snapshot, config)) = refreshed.filter(|_| !stale) {
                        crate::backend::commit_snapshot_hash(snapshot.state_hash.clone());
                        if let Some(snapshot) =
                            ui.apply_server_snapshot_at(snapshot, fetch_write_epoch)
                        {
                            let summaries = ui.resolved_host_summaries(&snapshot);
                            if !summaries.is_empty() {
                                ui.apply_hosts(summaries);
                            }
                            ui.apply_config(&config);
                            ui.snapshot.set(snapshot);
                        }
                    } else if immediate || refresh_failed || value["optimistic_online"] == true {
                        ui.overlay_committed_projection();
                    }
                    ui.runtime_clock.set(ui.now_ms());
                });
                if !config_only
                    && matches!(method, "comment.add" | "comment.update" | "comment.delete")
                {
                    let cid = value["card_id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| ui.card.get_untracked());
                    if !cid.is_empty() {
                        ui.overlay_card_timeline_writes(&cid);
                    }
                }
                if !skip_snapshot && !stale {
                    ui.prefetch_active_reports();
                    let open_card = ui.card.get_untracked();
                    if !open_card.is_empty() {
                        ui.ensure_card_timeline(open_card);
                    }
                }
                let failed = matches!(value["state"].as_str(), Some("failed" | "unknown"));
                if failed {
                    let msg = format_incomplete_outcome(method, &value);
                    ui.status.set(msg.clone());
                    ui.set_operation_error(msg);
                } else if is_true_offline_queued(&value) {
                    let host_name = crate::hosts::host_name(ui, &target_host);
                    ui.notify(format!("Saved offline · will sync when {host_name} reconnects"));
                } else {
                    match method {
                        "herdr.status" => ui.notify(format!(
                            "Runtime connected · {}",
                            value["core"]["id"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .unwrap_or("ready")
                        )),
                        "config.reload" => ui.notify("Configuration reloaded"),
                        "agent.setup" => ui.notify("Agent setup saved"),
                        "config.agents.save" => ui.notify(if is_terminal_env_save {
                            "Terminal environment settings saved"
                        } else {
                            "Agent settings saved"
                        }),
                        "host.env.refresh" => {
                            let shell = value["shell"].as_str().unwrap_or("shell");
                            let var_count = value["var_count"].as_u64().unwrap_or(0);
                            let full = value["full_env_captured"].as_bool().unwrap_or(false);
                            if full {
                                ui.notify(format!(
                                    "Refreshed terminal environment ({var_count} vars from {shell})"
                                ));
                            } else {
                                ui.notify(format!(
                                    "Refreshed terminal PATH from {shell} (full environment unavailable)"
                                ));
                            }
                        }
                        "project.agents" => ui.notify("Project Agents settings saved"),
                        "env.save" => ui.notify("Environment & Secrets saved"),
                        "scheduler.configure" => ui.notify("Scheduling settings saved"),
                        "project.update" => ui.notify("Project updated"),
                        "project.archive" => {
                            let name = value["name"].as_str().unwrap_or("Project");
                            ui.notify(format!(
                                "Archived project \"{name}\" · restore in Settings → Storage"
                            ));
                        }
                        "project.restore" => {
                            let name = value["name"].as_str().unwrap_or("Project");
                            let has_missing_secrets = value["missing_secrets"]
                                .as_array()
                                .is_some_and(|a| !a.is_empty());
                            let has_missing_runtimes = value["missing_profiles"]
                                .as_array()
                                .is_some_and(|a| !a.is_empty());
                            if has_missing_secrets || has_missing_runtimes {
                                ui.notify(format!(
                                    "Restored project \"{name}\" · reconfigure missing secrets/runtimes in Settings"
                                ));
                            } else {
                                ui.notify(format!("Restored project \"{name}\""));
                            }
                        }
                        "project.delete" => {
                            let name = value["name"].as_str().unwrap_or("Project");
                            ui.notify(format!("Deleted project \"{name}\""));
                        }
                        "project.github" => {
                            if let Some(repo) = value["github"]["repository"].as_str() {
                                ui.notify(format!("Linked to {repo}"));
                            } else {
                                ui.notify("Repository settings saved");
                            }
                        }
                        "github.sync.request" => ui.notify("GitHub synchronization queued"),
                        "github.source.disconnect" => ui.notify("GitHub repository disconnected"),
                        "workflow.save" => ui.notify("Workflow saved"),
                        "workflow.default.set" => {
                            ui.notify("Saved as default workflow for new Projects")
                        }
                        "workflow.default.reset" => {
                            ui.notify("Reset new Project workflow to built-in default")
                        }
                        "review.merge" if value["state"] == "merged" => ui.notify(format!(
                            "Merged into {}",
                            value["target_branch"].as_str().unwrap_or("target branch")
                        )),
                        "utilities.awake" => ui.notify(if value["awake"] == true {
                            "Host awake enabled"
                        } else {
                            "Host awake disabled"
                        }),
                        "utilities.configure"
                        | "notifications.read"
                        | "notifications.read_all"
                        | "comment.add"
                        | "comment.update"
                        | "card.move"
                        | "project.create"
                        | "tag.create" => ui.status.set("Saved".into()),
                        "card.create" | "github.issue.add" => {
                            if let Some(number) = value["number"].as_u64() {
                                ui.notify(format!("Created Card #{number}"));
                            } else {
                                ui.notify("Card created");
                            }
                        }
                        "worktree.create" => ui.notify("Managed worktree created"),
                        "worktree.promote" => ui.notify("Promoted worktree to Card"),
                        "worktree.remove" => ui.notify("Worktree deleted"),
                        "git.stage" => ui.notify("Staged changes"),
                        "git.unstage" => ui.notify("Unstaged changes"),
                        "git.discard" => ui.notify("Discarded local changes"),
                        "git.commit" => {
                            let short = value["short_sha"].as_str().unwrap_or("");
                            if value["pushed"] == true {
                                ui.notify(format!("Committed {short} & pushed"));
                            } else if value["amended"] == true {
                                ui.notify(format!("Amended commit {short}"));
                            } else {
                                ui.notify(format!("Committed {short}"));
                            }
                        }
                        "git.fetch" => {
                            let r = value["remote"].as_str().unwrap_or("remote");
                            ui.notify(format!("Fetched from {r}"));
                        }
                        "git.pull" => {
                            if value["fast_forwarded"] == true {
                                ui.notify("Fast-forwarded current branch");
                            } else {
                                ui.notify("Already up to date");
                            }
                        }
                        "git.push" => {
                            let r = value["remote"].as_str().unwrap_or("remote");
                            let b = value["branch"].as_str().unwrap_or("branch");
                            ui.notify(format!("Pushed {b} to {r}"));
                        }
                        "git.sync" => {
                            #[cfg(not(target_arch = "wasm32"))]
                            ui.notify(crate::terminals::worktrees::format_git_sync_summary(
                                &value, "branch",
                            ));
                            #[cfg(target_arch = "wasm32")]
                            ui.notify("Synced");
                        }
                        _ => ui.status.set(String::new()),
                    }
                }
                let active = ui.location() == source;
                match method {
                    "project.create" if active => {
                        if let Some(id) = value["id"].as_str() {
                            ui.project.set(id.into());
                            ui.card.set(String::new());
                            ui.page.set("board".into());
                        }
                    }
                    "project.archive" => {
                        ui.archive.projects_reload.update(|n| *n += 1);
                        if let Some(id) = value["project_id"].as_str() {
                            crate::projects::after_archive(ui, id);
                        }
                    }
                    "project.restore" => {
                        ui.archive.projects_reload.update(|n| *n += 1);
                        ui.overlays.project_restore_modal.set(None);
                    }
                    "project.delete" => {
                        if let Some(id) = value["project_id"].as_str() {
                            crate::projects::after_archive(ui, id);
                        }
                    }
                    "card.create" | "github.issue.add" | "github.item.add"
                        if active && !ui.is_mobile_shell() =>
                    {
                        if let Some(id) = value["id"].as_str() {
                            ui.open_card(id.into());
                            #[cfg(not(target_arch = "wasm32"))]
                            if source.page == "new-card" {
                                crate::navigation::replace(ui);
                            }
                        }
                    }
                    "review.merge"
                    | "github.pr.merge"
                    | "github.pr.refresh"
                    | "workflow.deliver"
                    | "workflow.decide"
                    | "card.hold_auto_merge"
                        if active && ui.current_card().is_some_and(|c| c.archived_at.is_some()) =>
                    {
                        ui.review.set(None);
                        ui.card.set(String::new());
                        ui.card_standalone.set(false);
                        ui.page.set("board".into());
                    }
                    "card.remove" if active => {
                        ui.card.set(String::new());
                        ui.page.set("board".into());
                    }
                    _ => {}
                }
                after(Ok(value));
                if immediate || refresh_failed || (!config_only && stale) {
                    refresh(ui);
                }
            }
            Ok(Err(e)) => {
                let error = format!("{e:#}");
                ui.status.set(error.clone());
                ui.set_operation_error(error.clone());
                after(Err(error));
            }
            Err(e) => {
                let error = e.to_string();
                ui.status.set(error.clone());
                ui.set_operation_error(error.clone());
                after(Err(error));
            }
        }
    });
}
pub fn move_card(ui: Ui, card_id: &str, target: &str) {
    let card = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card_id).cloned());
    if let Some(c) = card {
        let target_stage = target.to_owned();
        if !ui.has_rpc_dispatcher() {
            ui.snapshot.update(|s| {
                if let Some(cur) = s.cards.iter_mut().find(|x| x.id == c.id) {
                    cur.stage = target_stage;
                    cur.attention = None;
                    cur.human_gate = None;
                    cur.revision += 1;
                }
            });
            return;
        }
        if ui.is_entity_mutating_untracked(&c.id) {
            return;
        }
        let guard = ui.begin_in_flight_guard(
            c.id.clone(),
            submission::InFlightMutationKind::CardMove {
                stage: target_stage,
            },
        );
        dispatch_complete_concurrent(
            ui,
            "card.move",
            json!({"card_id":c.id,"revision":c.revision,"stage":target}),
            move |res| match res {
                Ok(_) => guard.finish(true, None),
                Err(err) => guard.finish(false, Some(format!("Failed to move Card: {err}"))),
            },
        );
    }
}
pub fn hold_auto_merge(ui: Ui, card_id: &str, fallback_revision: u64, hold: bool) {
    let prev = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card_id).cloned());
    let revision = prev
        .as_ref()
        .map(|c| c.revision)
        .unwrap_or(fallback_revision);
    if !ui.has_rpc_dispatcher() {
        ui.snapshot.update(|s| {
            if let Some(cur) = s.cards.iter_mut().find(|x| x.id == card_id) {
                cur.hold_auto_merge = hold;
                cur.revision += 1;
            }
        });
        return;
    }
    if ui.is_entity_mutating_untracked(card_id) {
        return;
    }
    let cid = card_id.to_owned();
    let guard = ui.begin_in_flight_guard(
        cid.clone(),
        submission::InFlightMutationKind::CardHoldAutoMerge { hold },
    );
    dispatch_complete_concurrent(
        ui,
        "card.hold_auto_merge",
        json!({"card_id":cid,"revision":revision,"hold":hold}),
        move |res| match res {
            Ok(_) => guard.finish(true, None),
            Err(err) => guard.finish(
                false,
                Some(format!("Failed to update auto-merge hold: {err}")),
            ),
        },
    );
}
fn enabled_bot_targets(bots: &[canban_types::Bot]) -> Vec<RuntimeConfig> {
    let mut out = Vec::with_capacity(bots.len());
    for bot in bots.iter().filter(|b| b.enabled) {
        let id = if !bot.slug.trim().is_empty() {
            bot.slug.trim().to_owned()
        } else {
            bot.id.clone()
        };
        if id.is_empty() || out.iter().any(|existing: &RuntimeConfig| existing.id == id) {
            continue;
        }
        let engine = if !bot.acp_agent.trim().is_empty() {
            Some(bot.acp_agent.trim().to_owned())
        } else if !bot.profile_id.trim().is_empty() {
            Some(bot.profile_id.trim().to_owned())
        } else {
            None
        };
        out.push(RuntimeConfig {
            id,
            name: Some(bot.name.clone()),
            enabled: bot.enabled,
            identity: true,
            preset: engine,
            model: bot.model.clone(),
            effort: bot.reasoning_effort.clone(),
            orchestrator: bot.orchestrator.clone(),
            role_instruction: bot.role_instruction.clone(),
            ..RuntimeConfig::default()
        });
    }
    out
}

pub fn load_text(ui: Ui, method: &'static str, params: Value) {
    let generation = ui.output_review.output_request.get_untracked() + 1;
    ui.output_review.output_request.set(generation);
    ui.output_review.output.set("Loading…".into());
    if !ui.is_backend_connected() {
        ui.status
            .set("Gallery preview: no AppServer connected".into());
        return;
    }
    let active_project = ui.project.get_untracked();
    ui.spawn(async move {
        let result: Result<anyhow::Result<Value>, &'static str> = Ok(ui
            .call_routed_async(method, params, Some(active_project.as_str()))
            .await);
        if ui.output_review.output_request.get_untracked() != generation {
            return;
        }
        ui.output_review
            .output_observed_at
            .set(if method == "overview.preview" {
                result
                    .as_ref()
                    .ok()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|v| v["observed_at"].as_u64())
            } else {
                None
            });
        ui.output_review.output.set(match result {
            Ok(Ok(v)) if method == "overview.preview" => format!(
                "{} · {}\n\n{}",
                v["source"].as_str().unwrap_or("Execution context"),
                v["terminal"].as_str().unwrap_or(""),
                v["text"].as_str().unwrap_or("")
            ),
            Ok(Ok(v)) => v["body"]
                .as_str()
                .or(v["text"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string()),
            Ok(Err(e)) => format!("Unable to load: {e:#}"),
            Err(e) => e.to_string(),
        });
    });
}

pub fn open_resource(ui: Ui, card_id: String, path: String) {
    if !ui.is_backend_connected() {
        ui.status
            .set("Gallery preview: no AppServer connected".into());
        return;
    }
    let host_id = ui
        .snapshot
        .with_untracked(|s| s.card_host(&card_id).to_owned());
    let backend = ui.backend();
    ui.spawn(async move {
        match blocking(move || {
            let call = |method: &str, params: Value| -> anyhow::Result<Value> {
                if let Some(ref b) = backend {
                    b.call_routed(method, crate::with_ui_projection(method, params), None)
                } else {
                    crate::routed_call(method, params, None)
                }
            };
            let local_open_path = if host_id == "local" {
                let value = call(
                    "resource.materialize",
                    json!({"card_id": card_id, "path": path, "host_id": "local"}),
                )?;
                value["path"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Attachment path is missing"))?
                    .to_owned()
            } else {
                // Materialize remote attachment bytes into local scratch cache before opening locally.
                let value = call(
                    "resource.read",
                    json!({"card_id": card_id, "path": path, "host_id": host_id}),
                )?;
                let scratch_dir = std::env::temp_dir()
                    .join("canban-remote-resources")
                    .join(&card_id);
                std::fs::create_dir_all(&scratch_dir)?;
                let filename = std::path::Path::new(&path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("attachment");
                let dest = scratch_dir.join(filename);
                if let Some(bytes) = value["bytes"].as_array() {
                    let raw: Vec<u8> = bytes
                        .iter()
                        .filter_map(|b| b.as_u64().map(|n| n as u8))
                        .collect();
                    std::fs::write(&dest, raw)?;
                } else if let Some(text) = value["body"].as_str().or(value["text"].as_str()) {
                    std::fs::write(&dest, text)?;
                } else {
                    anyhow::bail!("Remote attachment content is empty");
                }
                dest.to_string_lossy().into_owned()
            };
            crate::platform::open_external(&local_open_path)?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        {
            Ok(Ok(())) => ui.notify("Attachment opened"),
            Ok(Err(e)) => ui.set_operation_error(format!("Unable to open attachment: {e:#}")),
            Err(e) => ui.status.set(e.to_string()),
        }
    });
}

pub fn copy_text(ui: Ui, value: String) {
    drop(set_clipboard_text(&value));
    ui.notify("Copied to clipboard");
}
pub struct ParsedTimelinePage {
    pub events: Vec<Event>,
    pub highwater: u64,
    pub has_more_before: bool,
    pub oldest_sequence: Option<u64>,
}

pub fn parse_timeline_page(val: &Value) -> ParsedTimelinePage {
    let events = val["events"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let mut normalized = v.clone();
                    if let Some(obj) = normalized.as_object_mut()
                        && obj.contains_key("message")
                        && obj.contains_key("body")
                    {
                        obj.remove("body");
                    }
                    serde_json::from_value::<Event>(normalized).ok()
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let highwater = val["highwater"]
        .as_u64()
        .unwrap_or_else(|| confirmed_max_sequence(&events));
    let has_more_before = val["has_more_before"].as_bool().unwrap_or(false);
    let oldest_sequence = val["oldest_sequence"].as_u64().or_else(|| {
        events
            .iter()
            .find(|e| e.data["pending"] != true)
            .map(|e| e.sequence)
    });
    ParsedTimelinePage {
        events,
        highwater,
        has_more_before,
        oldest_sequence,
    }
}

fn merge_events_by_id(target: &mut Vec<Event>, incoming: Vec<Event>) {
    for ev in incoming {
        if let Some(existing) = target.iter_mut().find(|e| e.id == ev.id) {
            *existing = ev;
        } else {
            target.push(ev);
        }
    }
    target.sort_by_key(|e| e.sequence);
}

pub fn confirmed_max_sequence(events: &[Event]) -> u64 {
    events
        .iter()
        .filter(|e| e.data["pending"] != true)
        .map(|e| e.sequence)
        .max()
        .unwrap_or(0)
}

fn cap_card_timeline_events(state: &mut CardTimelineState) {
    let cap = if state.history_expanded {
        DESKTOP_CARD_TIMELINE_MAX_EXPANDED_EVENTS
    } else {
        DESKTOP_CARD_TIMELINE_MAX_EVENTS
    };
    if state.events.len() > cap {
        let drop_count = state.events.len() - cap;
        state.events.drain(..drop_count);
        state.oldest_seq = state
            .events
            .iter()
            .find(|e| e.data["pending"] != true)
            .map(|e| e.sequence)
            .or_else(|| state.events.first().map(|e| e.sequence));
        state.has_more_before = true;
    }
}

pub fn apply_tail_page(
    state: &mut CardTimelineState,
    mut events: Vec<Event>,
    highwater: u64,
    has_more_before: bool,
    oldest_seq: Option<u64>,
    writes: &mut submission::CommittedWrites,
    card_id: &str,
) {
    writes.reconcile_card_events(card_id, &events);
    writes.overlay_card_events(card_id, &mut events);
    state.oldest_seq = oldest_seq.or_else(|| {
        events
            .iter()
            .find(|e| e.data["pending"] != true)
            .map(|e| e.sequence)
    });
    state.highwater = state
        .highwater
        .max(highwater)
        .max(confirmed_max_sequence(&events));
    state.has_more_before = has_more_before;
    state.history_expanded = false;
    state.events = events;
    cap_card_timeline_events(state);
    state.loading = false;
    state.initialized = true;
}

pub fn apply_incremental_page(
    state: &mut CardTimelineState,
    events: Vec<Event>,
    highwater: u64,
    writes: &mut submission::CommittedWrites,
    card_id: &str,
) {
    writes.reconcile_card_events(card_id, &events);
    for ev in &events {
        if ev.kind == "comment.updated"
            && let Some(target_id) = ev.data["comment_id"].as_str()
            && let Some(target) = state.events.iter_mut().find(|e| e.id == target_id)
            && target.kind != "comment.deleted"
        {
            if let Some(body) = ev
                .data
                .get("body")
                .and_then(Value::as_str)
                .or_else(|| (!ev.message.is_empty()).then_some(ev.message.as_str()))
            {
                target.message = body.to_owned();
                target.data["body"] = json!(body);
            }
            if let Some(rev) = ev.data["revision"].as_u64() {
                target.data["revision"] = json!(rev);
            }
            if let Some(edited_at) = ev.data["edited_at"].as_u64() {
                target.data["edited_at"] = json!(edited_at);
            }
        } else if ev.kind == "comment.deleted"
            && let Some(target_id) = ev.data["comment_id"].as_str()
            && let Some(target) = state.events.iter_mut().find(|e| e.id == target_id)
        {
            target.kind = "comment.deleted".into();
            target.message = "Comment deleted".into();
            target.data["comment_id"] = json!(target_id);
            if let Some(rev) = ev.data["revision"].as_u64() {
                target.data["revision"] = json!(rev);
            }
            if let Some(deleted_at) = ev.data["deleted_at"].as_u64() {
                target.data["deleted_at"] = json!(deleted_at);
            }
        }
    }
    merge_events_by_id(&mut state.events, events);
    writes.overlay_card_events(card_id, &mut state.events);
    if state.oldest_seq.is_none() {
        state.oldest_seq = state
            .events
            .iter()
            .find(|e| e.data["pending"] != true)
            .map(|e| e.sequence);
    }
    state.highwater = state
        .highwater
        .max(highwater)
        .max(confirmed_max_sequence(&state.events));
    cap_card_timeline_events(state);
    state.loading = false;
    state.initialized = true;
}

pub fn apply_older_page(
    state: &mut CardTimelineState,
    events: Vec<Event>,
    has_more_before: bool,
    oldest_seq: Option<u64>,
    writes: &mut submission::CommittedWrites,
    card_id: &str,
) {
    writes.reconcile_card_events(card_id, &events);
    merge_events_by_id(&mut state.events, events);
    writes.overlay_card_events(card_id, &mut state.events);
    state.oldest_seq = match (state.oldest_seq, oldest_seq) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
    .or_else(|| state.events.first().map(|e| e.sequence));
    state.has_more_before = has_more_before;
    state.history_expanded = true;
    cap_card_timeline_events(state);
    state.loading_older = false;
}

pub fn apply_around_page(
    state: &mut CardTimelineState,
    events: Vec<Event>,
    has_more_before: bool,
    writes: &mut submission::CommittedWrites,
    card_id: &str,
) {
    writes.reconcile_card_events(card_id, &events);
    merge_events_by_id(&mut state.events, events);
    writes.overlay_card_events(card_id, &mut state.events);
    state.oldest_seq = state.events.first().map(|e| e.sequence);
    state.has_more_before = has_more_before;
    state.history_expanded = true;
    cap_card_timeline_events(state);
    state.loading_older = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_dismiss_closes_only_card_and_new_card_when_unblocked() {
        assert_eq!(
            workspace_dismiss_action("card", false),
            Some(WorkspaceDismiss::CloseCard)
        );
        assert_eq!(
            workspace_dismiss_action("new-card", false),
            Some(WorkspaceDismiss::CloseNewCard)
        );
        assert_eq!(workspace_dismiss_action("board", false), None);
        assert_eq!(workspace_dismiss_action("review", false), None);
        assert_eq!(workspace_dismiss_action("card", true), None);
        assert_eq!(workspace_dismiss_action("new-card", true), None);
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct DynamicViolation {
        line: usize,
        snippet: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum ScanTok {
        Ident(String, usize),
        Punct(char, usize),
        DoublePipe(usize),
        Arrow(usize),
        FatArrow(usize),
    }

    fn lex_non_test_tokens(src: &str) -> Vec<ScanTok> {
        // Store each char with its 1-based line number, replacing comments and literals with spaces.
        let raw: Vec<(char, usize)> = {
            let mut line = 1usize;
            src.chars()
                .map(|c| {
                    let cur = line;
                    if c == '\n' {
                        line += 1;
                    }
                    (c, cur)
                })
                .collect()
        };
        let mut clean = raw.clone();
        let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let raw_str_start = |pos: usize, prefix_b: bool| -> Option<(usize, usize)> {
            let mut p = pos;
            if prefix_b {
                if raw.get(p)?.0 != 'b' {
                    return None;
                }
                p += 1;
            }
            if raw.get(p)?.0 != 'r' {
                return None;
            }
            p += 1;
            let mut hashes = 0usize;
            while raw.get(p).is_some_and(|(c, _)| *c == '#') {
                hashes += 1;
                p += 1;
            }
            (raw.get(p).is_some_and(|(c, _)| *c == '"')).then_some((p + 1, hashes))
        };

        let mut i = 0usize;
        while i < raw.len() {
            let ch = raw[i].0;
            if ch == '/' && raw.get(i + 1).is_some_and(|(c, _)| *c == '/') {
                while i < raw.len() && raw[i].0 != '\n' {
                    clean[i].0 = ' ';
                    i += 1;
                }
                continue;
            }
            if ch == '/' && raw.get(i + 1).is_some_and(|(c, _)| *c == '*') {
                clean[i].0 = ' ';
                clean[i + 1].0 = ' ';
                i += 2;
                let mut depth = 1usize;
                while i < raw.len() && depth > 0 {
                    if raw[i].0 == '/' && raw.get(i + 1).is_some_and(|(c, _)| *c == '*') {
                        clean[i].0 = ' ';
                        clean[i + 1].0 = ' ';
                        depth += 1;
                        i += 2;
                    } else if raw[i].0 == '*' && raw.get(i + 1).is_some_and(|(c, _)| *c == '/') {
                        clean[i].0 = ' ';
                        clean[i + 1].0 = ' ';
                        depth -= 1;
                        i += 2;
                    } else {
                        clean[i].0 = ' ';
                        i += 1;
                    }
                }
                continue;
            }
            if let Some((start, hashes)) =
                raw_str_start(i, false).or_else(|| raw_str_start(i, true))
                && (i == 0 || !is_ident(raw[i - 1].0))
            {
                for item in &mut clean[i..start] {
                    item.0 = ' ';
                }
                i = start;
                while i < raw.len() {
                    if raw[i].0 == '"' {
                        let mut matched = 0usize;
                        while matched < hashes
                            && raw.get(i + 1 + matched).is_some_and(|(c, _)| *c == '#')
                        {
                            matched += 1;
                        }
                        if matched == hashes {
                            for item in &mut clean[i..=i + hashes] {
                                item.0 = ' ';
                            }
                            i += 1 + hashes;
                            break;
                        }
                    }
                    clean[i].0 = ' ';
                    i += 1;
                }
                continue;
            }
            if (ch == '"' || (ch == 'b' && raw.get(i + 1).is_some_and(|(c, _)| *c == '"')))
                && (ch == '"' || i == 0 || !is_ident(raw[i - 1].0))
            {
                let end_prefix = i + if ch == 'b' { 2 } else { 1 };
                for item in &mut clean[i..end_prefix] {
                    item.0 = ' ';
                }
                i = end_prefix;
                while i < raw.len() {
                    if raw[i].0 == '\\' {
                        clean[i].0 = ' ';
                        if let Some(next) = clean.get_mut(i + 1) {
                            next.0 = ' ';
                        }
                        i += 2;
                    } else if raw[i].0 == '"' {
                        clean[i].0 = ' ';
                        i += 1;
                        break;
                    } else {
                        clean[i].0 = ' ';
                        i += 1;
                    }
                }
                continue;
            }
            if ch == '\'' || (ch == 'b' && raw.get(i + 1).is_some_and(|(c, _)| *c == '\'')) {
                let q = if ch == 'b' { i + 1 } else { i };
                if raw.get(q + 1).is_some_and(|(c, _)| *c == '\\') {
                    let end = (q + 1).min(clean.len() - 1);
                    for item in &mut clean[i..=end] {
                        item.0 = ' ';
                    }
                    i = q + 2;
                    while i < raw.len() {
                        if raw[i].0 == '\\' {
                            clean[i].0 = ' ';
                            if let Some(next) = clean.get_mut(i + 1) {
                                next.0 = ' ';
                            }
                            i += 2;
                        } else if raw[i].0 == '\'' {
                            clean[i].0 = ' ';
                            i += 1;
                            break;
                        } else {
                            clean[i].0 = ' ';
                            i += 1;
                        }
                    }
                    continue;
                } else if raw.get(q + 1).is_some_and(|(c, _)| *c != '\'')
                    && raw.get(q + 2).is_some_and(|(c, _)| *c == '\'')
                {
                    for item in &mut clean[i..=q + 2] {
                        item.0 = ' ';
                    }
                    i = q + 3;
                    continue;
                }
            }
            i += 1;
        }

        // Tokenize cleaned source
        let mut raw_tokens = Vec::new();
        let mut p = 0usize;
        while p < clean.len() {
            let (ch, line) = clean[p];
            if ch.is_whitespace() {
                p += 1;
                continue;
            }
            if ch.is_ascii_alphabetic() || ch == '_' {
                let start = p;
                while p < clean.len() && is_ident(clean[p].0) {
                    p += 1;
                }
                let text: String = clean[start..p].iter().map(|(c, _)| *c).collect();
                raw_tokens.push(ScanTok::Ident(text, line));
                continue;
            }
            if ch == '|' && clean.get(p + 1).is_some_and(|(c, _)| *c == '|') {
                raw_tokens.push(ScanTok::DoublePipe(line));
                p += 2;
                continue;
            }
            if ch == '-' && clean.get(p + 1).is_some_and(|(c, _)| *c == '>') {
                raw_tokens.push(ScanTok::Arrow(line));
                p += 2;
                continue;
            }
            if ch == '=' && clean.get(p + 1).is_some_and(|(c, _)| *c == '>') {
                raw_tokens.push(ScanTok::FatArrow(line));
                p += 2;
                continue;
            }
            raw_tokens.push(ScanTok::Punct(ch, line));
            p += 1;
        }

        // Filter out `#[cfg(test)]` annotated items
        let mut tokens = Vec::with_capacity(raw_tokens.len());
        let mut k = 0usize;
        while k < raw_tokens.len() {
            let is_cfg_test = matches!(
                raw_tokens.get(k..k + 7),
                Some([
                    ScanTok::Punct('#', _),
                    ScanTok::Punct('[', _),
                    ScanTok::Ident(cfg, _),
                    ScanTok::Punct('(', _),
                    ScanTok::Ident(test, _),
                    ScanTok::Punct(')', _),
                    ScanTok::Punct(']', _),
                ]) if cfg == "cfg" && test == "test"
            );
            if is_cfg_test {
                k += 7;
                // Skip any chained outer attributes `#[...]`
                while matches!(
                    raw_tokens.get(k..k + 2),
                    Some([ScanTok::Punct('#', _), ScanTok::Punct('[', _)])
                ) {
                    k += 2;
                    let mut adepth = 1usize;
                    while k < raw_tokens.len() && adepth > 0 {
                        match raw_tokens[k] {
                            ScanTok::Punct('[', _) => adepth += 1,
                            ScanTok::Punct(']', _) => adepth -= 1,
                            _ => {}
                        }
                        k += 1;
                    }
                }
                // Skip item up to matching `{ ... }` or `;`
                let mut depth = 0usize;
                while k < raw_tokens.len() {
                    match raw_tokens[k] {
                        ScanTok::Punct('{', _) => {
                            depth += 1;
                            k += 1;
                            while k < raw_tokens.len() && depth > 0 {
                                match raw_tokens[k] {
                                    ScanTok::Punct('{', _) => depth += 1,
                                    ScanTok::Punct('}', _) => depth -= 1,
                                    _ => {}
                                }
                                k += 1;
                            }
                            break;
                        }
                        ScanTok::Punct(';', _) if depth == 0 => {
                            k += 1;
                            break;
                        }
                        _ => k += 1,
                    }
                }
                continue;
            }
            tokens.push(raw_tokens[k].clone());
            k += 1;
        }
        tokens
    }

    fn skip_balanced(tokens: &[ScanTok], start: usize, open: char, close: char) -> usize {
        let mut depth = 0usize;
        let mut i = start;
        while i < tokens.len() {
            match tokens[i] {
                ScanTok::Punct(c, _) if c == open => depth += 1,
                ScanTok::Punct(c, _) if c == close => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        tokens.len()
    }

    fn can_start_closure_before(prev: Option<&ScanTok>) -> bool {
        match prev {
            None => true,
            Some(
                ScanTok::Punct('(' | '[' | '{' | ',' | ';' | '=' | ':', _)
                | ScanTok::Arrow(_)
                | ScanTok::FatArrow(_),
            ) => true,
            Some(ScanTok::Ident(id, _)) => matches!(id.as_str(), "move" | "return" | "else"),
            _ => false,
        }
    }

    fn match_closure_header(tokens: &[ScanTok], pos: usize) -> Option<usize> {
        let mut p = pos;
        let has_move = matches!(tokens.get(p), Some(ScanTok::Ident(id, _)) if id == "move");
        if has_move {
            p += 1;
        } else if !can_start_closure_before(pos.checked_sub(1).and_then(|i| tokens.get(i))) {
            return None;
        }
        match tokens.get(p) {
            Some(ScanTok::DoublePipe(_)) => p += 1,
            Some(ScanTok::Punct('|', _)) => {
                p += 1;
                let mut angle = 0usize;
                let mut paren = 0usize;
                while p < tokens.len() {
                    match &tokens[p] {
                        ScanTok::Punct('|', _) if angle == 0 && paren == 0 => {
                            p += 1;
                            break;
                        }
                        ScanTok::Punct('<', _) => angle += 1,
                        ScanTok::Punct('>', _) => angle = angle.saturating_sub(1),
                        ScanTok::Punct('(', _) => paren += 1,
                        ScanTok::Punct(')', _) => paren = paren.saturating_sub(1),
                        ScanTok::Punct(';' | '{' | '}', _) => return None,
                        _ => {}
                    }
                    p += 1;
                }
            }
            _ => return None,
        }
        Some(p)
    }

    fn skip_closure_body(tokens: &[ScanTok], after_params: usize, limit: usize) -> usize {
        let mut p = after_params;
        if matches!(tokens.get(p), Some(ScanTok::Arrow(_))) {
            while p < limit && !matches!(tokens.get(p), Some(ScanTok::Punct('{' | ',' | ')', _))) {
                p += 1;
            }
        }
        if p < limit && matches!(tokens.get(p), Some(ScanTok::Punct('{', _))) {
            return skip_balanced(tokens, p, '{', '}').min(limit);
        }
        let mut p_depth = 0usize;
        let mut b_depth = 0usize;
        let mut c_depth = 0usize;
        while p < limit {
            match &tokens[p] {
                ScanTok::Punct('(', _) => p_depth += 1,
                ScanTok::Punct(')', _) => {
                    if p_depth == 0 && b_depth == 0 && c_depth == 0 {
                        return p;
                    }
                    p_depth = p_depth.saturating_sub(1);
                }
                ScanTok::Punct('[', _) => b_depth += 1,
                ScanTok::Punct(']', _) => b_depth = b_depth.saturating_sub(1),
                ScanTok::Punct('{', _) => c_depth += 1,
                ScanTok::Punct('}', _) => {
                    if p_depth == 0 && b_depth == 0 && c_depth == 0 {
                        return p;
                    }
                    c_depth = c_depth.saturating_sub(1);
                }
                ScanTok::Punct(',' | ';', _) if p_depth == 0 && b_depth == 0 && c_depth == 0 => {
                    return p;
                }
                _ => {}
            }
            p += 1;
        }
        limit
    }

    fn scan_dynamic_violations(src: &str) -> Vec<DynamicViolation> {
        let tokens = lex_non_test_tokens(src);
        let mut violations = Vec::new();
        let mut i = 0usize;
        while i + 1 < tokens.len() {
            let is_dynamic = matches!(
                (&tokens[i], &tokens[i + 1]),
                (ScanTok::Ident(name, _), ScanTok::Punct('(', _)) if name == "dynamic"
            );
            if !is_dynamic {
                i += 1;
                continue;
            }
            let arg_start = i + 2;
            let arg_end = skip_balanced(&tokens, i + 1, '(', ')');
            let body_end = arg_end.saturating_sub(1);
            let mut cursor = match_closure_header(&tokens, arg_start).unwrap_or(arg_start);
            if matches!(tokens.get(cursor), Some(ScanTok::Arrow(_))) {
                while cursor < body_end
                    && !matches!(tokens.get(cursor), Some(ScanTok::Punct('{', _)))
                {
                    cursor += 1;
                }
            }
            while cursor < body_end {
                if matches!(
                    (tokens.get(cursor), tokens.get(cursor + 1)),
                    (Some(ScanTok::Ident(name, _)), Some(ScanTok::Punct('(', _)))
                        if name == "computed" || name == "untracked"
                ) {
                    cursor = skip_balanced(&tokens, cursor + 1, '(', ')').min(body_end);
                    continue;
                }
                if let Some(after_params) = match_closure_header(&tokens, cursor) {
                    cursor = skip_closure_body(&tokens, after_params, body_end);
                    continue;
                }
                if let (
                    Some(ScanTok::Punct('.', _)),
                    Some(ScanTok::Ident(field, line)),
                    Some(ScanTok::Punct('.', _)),
                    Some(ScanTok::Ident(method, _)),
                    Some(ScanTok::Punct('(', _)),
                ) = (
                    tokens.get(cursor),
                    tokens.get(cursor + 1),
                    tokens.get(cursor + 2),
                    tokens.get(cursor + 3),
                    tokens.get(cursor + 4),
                ) && matches!(field.as_str(), "snapshot" | "runtime_clock")
                    && matches!(method.as_str(), "get" | "with")
                {
                    violations.push(DynamicViolation {
                        line: *line,
                        snippet: format!("{field}.{method}(...)"),
                    });
                }
                cursor += 1;
            }
            i += 1;
        }
        violations
    }

    #[test]
    fn dynamic_guard_scanner_catches_direct_reads_and_allows_leaf_closures() {
        let bad = r#"
            fn broken(ui: Ui) {
                dynamic(move || {
                    let s = ui.snapshot.get();
                    view().child(label(move || ui.runtime_clock.get().to_string()))
                });
                dynamic(move || if flag || ui.runtime_clock.get() > 0 { 1 } else { 0 });
            }
        "#;
        let v = scan_dynamic_violations(bad);
        assert_eq!(
            v.iter().map(|x| x.snippet.as_str()).collect::<Vec<_>>(),
            vec!["snapshot.get(...)", "runtime_clock.get(...)"]
        );

        let good = r#"
            fn safe(ui: Ui) {
                let model = computed(move || ui.snapshot.with(|s| s.cards.len()));
                dynamic(move || {
                    let n = model.get();
                    let now_untracked = ui.runtime_clock.get_untracked();
                    view()
                        .child(label(move || format!("{n} {}", ui.runtime_clock.get())))
                        .child(compact_action("Go", Variant::Quiet, move |_| {
                            let _ = ui.snapshot.with_untracked(|s| s.cards.len());
                        }))
                        .disabled(move || ui.snapshot.with(|s| s.cards.is_empty()))
                        .child(when(move || ui.snapshot.with(|s| !s.cards.is_empty()), move || {
                            view()
                        }))
                });
            }
            #[cfg(test)]
            mod tests {
                fn allowed_in_tests(ui: Ui) {
                    dynamic(move || ui.snapshot.get());
                }
            }
        "#;
        assert!(scan_dynamic_violations(good).is_empty());
    }

    #[test]
    fn dynamic_blocks_do_not_directly_track_full_snapshot_or_runtime_clock() {
        fn collect_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect_rs(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&src_dir, &mut files);
        files.sort();
        let mut all_violations = Vec::new();
        for path in files {
            let src = std::fs::read_to_string(&path).unwrap();
            for v in scan_dynamic_violations(&src) {
                let rel = path.strip_prefix(&src_dir).unwrap_or(&path);
                all_violations.push(format!("{}:{}: {}", rel.display(), v.line, v.snippet));
            }
        }
        assert!(
            all_violations.is_empty(),
            "Found direct tracked ui.snapshot / ui.runtime_clock reads inside dynamic(...) blocks:\n{}",
            all_violations.join("\n")
        );
    }
}
