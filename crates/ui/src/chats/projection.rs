//! Pure read-only Snapshot and ChatMessage projections for multi-host Chats UI.
//!
//! ## Owned Invariants & Boundaries
//! - **Pure projection boundary**: Every function in this module is a pure, deterministic query over
//!   `&Snapshot`, `&[HostSummary]`, and `&[ChatMessage]` — zero `Ui` signals, zero RPCs, and zero
//!   wall-clock reads (timestamps are passed explicitly as `now_ms`).
//! - **Multi-host visibility parity**: Unread counts, Needs-You counts, machine/project groups,
//!   and primary bot visibility apply identical host-scoping and archived/card filtering across
//!   Desktop Rail, Chats Sidebar, Mobile tabs, and DST parity oracles.
//! - **Streaming & tool-group summaries**: Tool activity grouping and streaming phase classification
//!   derive solely from message parts and active ACP session states so Desktop and Mobile render
//!   consistent progress states without duplicating heuristics.
use super::state::{LEGACY_CHIEF_BOT_ID, LEGACY_CHIEF_THREAD_ID};
use canban_types::{
    AcpSessionState, Bot, BotScope, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatThreadSummary, GLOBAL_PROJECT_ID, HostConnectionState, HostSummary, MAIN_BOT_ID,
    MAIN_THREAD_ID, PendingAction, PendingActionStatus, Project, Snapshot, ThreadOwner,
    bot_thread_id, is_global_project_id,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Whether a chat thread is visible in the `Chats` surface (excludes archived threads
/// and card threads; includes Bots, external channel threads, and conversations).
pub fn is_visible_chat_thread(thread: &ChatThreadSummary) -> bool {
    !thread.archived
        && (is_main_thread_id(&thread.id)
            || thread.owner.is_conversation()
            || matches!(thread.owner, ThreadOwner::Bot { .. })
            || thread.external_channel.is_some())
}

/// Exact set of `ChatThreadSummary::id` values rendered in the `Chats` surface across ALL hosts
/// (operating-host main bot, all existing bots in `snapshot.bots` including active remote main bots
/// and custom bots, host-scoped non-archived external channel threads bound to an existing bot on
/// the same host, and non-archived conversation threads).
pub fn rendered_chat_thread_ids_all_hosts(
    snapshot: &Snapshot,
    operating_host: &str,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();

    // 1. Primary threads for all bots present in `snapshot.bots` (local + remote, main + custom).
    let mut existing_bots_by_host: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut has_operating_main = false;
    for bot in &snapshot.bots {
        let bot_host = snapshot.host_of(&bot.id);
        let bare_bot_id = strip_host_prefix(&bot.id);
        let is_main = is_main_bot(bot);
        if is_main && bot_host == operating_host {
            has_operating_main = true;
        }
        existing_bots_by_host.insert((bot_host, if is_main { MAIN_BOT_ID } else { bare_bot_id }));
        if let Some(t) = find_bot_primary_thread(snapshot, bot) {
            ids.insert(t.id.clone());
        }
    }

    // Fallback: if `snapshot.bots` does not yet contain the operating host's main bot,
    // still include the operating host's deduplicated main thread (if present).
    if !has_operating_main {
        let main_primary = snapshot
            .chat_threads
            .iter()
            .find(|t| {
                !t.archived
                    && t.external_channel.is_none()
                    && snapshot.host_of(&t.id) == operating_host
                    && (is_main_thread_id(&t.id)
                        || (matches!(t.owner, ThreadOwner::Bot { .. })
                            && t.bot_id.as_deref().is_some_and(is_main_bot_id)))
            })
            .or_else(|| {
                snapshot.chat_threads.iter().find(|t| {
                    !t.archived
                        && t.external_channel.is_none()
                        && snapshot.host_of(&t.id) == operating_host
                        && is_main_thread_id(&t.id)
                })
            });
        if let Some(t) = main_primary {
            ids.insert(t.id.clone());
            existing_bots_by_host.insert((snapshot.host_of(&t.id), MAIN_BOT_ID));
        }
    }

    // 2. Non-archived external channel threads bound to an existing bot on the same host, and
    // 3. Non-archived conversation threads across all hosts.
    for thread in &snapshot.chat_threads {
        if thread.archived {
            continue;
        }
        if thread.owner.is_conversation() {
            ids.insert(thread.id.clone());
        } else if let Some(ext) = thread.external_channel.as_ref() {
            let thread_host = entity_host_with_fallback(snapshot, &thread.id, &[&ext.bound_bot_id]);
            let bare_bound = strip_host_prefix(ext.bound_bot_id.trim());
            let canonical_bound = if is_main_bot_id(bare_bound) {
                MAIN_BOT_ID
            } else {
                bare_bound
            };
            if !canonical_bound.is_empty()
                && existing_bots_by_host.contains(&(thread_host, canonical_bound))
            {
                ids.insert(thread.id.clone());
            }
        }
    }

    ids
}

/// Exact set of `ChatThreadSummary::id` values rendered in the `Chats` surface.
pub fn rendered_chat_thread_ids(snapshot: &Snapshot, operating_host: &str) -> BTreeSet<String> {
    rendered_chat_thread_ids_all_hosts(snapshot, operating_host)
}

fn is_visible_pending_action_in_rendered(
    rendered: &BTreeSet<String>,
    action: &PendingAction,
) -> bool {
    if action.status != PendingActionStatus::Open {
        return false;
    }
    if action.kind == "channel_pairing" {
        return true;
    }
    let tid = action.thread_id.trim();
    if tid.is_empty() || is_main_thread_id(tid) {
        return true;
    }
    rendered.contains(tid)
}

/// Total unread message count across threads rendered in `Chats` across all hosts.
pub fn visible_chats_unread_count_all_hosts(snapshot: &Snapshot) -> usize {
    let op_host = operating_host_id_from_snapshot(snapshot);
    visible_chats_unread_count_for_host(snapshot, &op_host)
}

/// Total unread message count across threads actually rendered in `Chats` (with `operating_host` fallback).
pub fn visible_chats_unread_count_for_host(snapshot: &Snapshot, operating_host: &str) -> usize {
    let rendered = rendered_chat_thread_ids(snapshot, operating_host);
    snapshot
        .chat_threads
        .iter()
        .filter(|t| rendered.contains(&t.id))
        .map(|t| t.unread_count as usize)
        .sum()
}

/// Total unread message count across threads actually visible in `Chats`.
pub fn visible_chats_unread_count(snapshot: &Snapshot) -> usize {
    visible_chats_unread_count_all_hosts(snapshot)
}

/// Whether a `PendingAction` is open and belongs to a rendered `Chats` thread (or main/global).
pub fn is_visible_pending_action_for_host(
    snapshot: &Snapshot,
    operating_host: &str,
    action: &PendingAction,
) -> bool {
    let rendered = rendered_chat_thread_ids(snapshot, operating_host);
    is_visible_pending_action_in_rendered(&rendered, action)
}

/// Whether a `PendingAction` is open and belongs to a visible `Chats` thread (or main/global).
pub fn is_visible_pending_action(snapshot: &Snapshot, action: &PendingAction) -> bool {
    let op_host = operating_host_id_from_snapshot(snapshot);
    is_visible_pending_action_for_host(snapshot, &op_host, action)
}

/// Count of open `PendingAction` records requiring human attention across all hosts in rendered `Chats` threads.
pub fn needs_you_count_all_hosts(snapshot: &Snapshot) -> usize {
    let op_host = operating_host_id_from_snapshot(snapshot);
    needs_you_count_for_host(snapshot, &op_host)
}

/// Count of open `PendingAction` records requiring human attention in rendered `Chats` threads.
pub fn needs_you_count_for_host(snapshot: &Snapshot, operating_host: &str) -> usize {
    let rendered = rendered_chat_thread_ids(snapshot, operating_host);
    snapshot
        .pending_actions
        .iter()
        .filter(|a| is_visible_pending_action_in_rendered(&rendered, a))
        .count()
}

/// Count of open `PendingAction` records requiring human attention in visible `Chats` threads.
pub fn needs_you_count(snapshot: &Snapshot) -> usize {
    needs_you_count_all_hosts(snapshot)
}

/// 2-level `Machine -> Projects` section shared by Desktop, Mobile, and DST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineProjectGroup<P> {
    pub host_id: String,
    pub machine_name: String,
    pub offline: bool,
    pub offline_connection: Option<HostConnectionState>,
    pub next_retry_at: Option<u64>,
    pub projects: Vec<P>,
}

/// 2-level `Machine -> General + Projects` section shared by Desktop sidebar, Mobile Chats, and DST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineChatGroup<G, P> {
    pub host_id: String,
    pub machine_name: String,
    pub offline: bool,
    pub offline_connection: Option<HostConnectionState>,
    pub next_retry_at: Option<u64>,
    pub general: Option<G>,
    pub projects: Vec<P>,
}

struct MachineMeta {
    is_local: bool,
    machine_name: String,
    offline: bool,
    offline_connection: Option<HostConnectionState>,
    next_retry_at: Option<u64>,
}

fn resolve_machine_meta(snapshot: &Snapshot, hosts: &[HostSummary], host_id: &str) -> MachineMeta {
    let summary = hosts
        .iter()
        .find(|h| h.id == host_id)
        .or_else(|| snapshot.client.summary_for_host(host_id));
    let is_local = host_id == "local" || summary.is_some_and(|h| h.is_local);
    let machine_name = summary
        .map(|h| h.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if is_local {
                "Local".to_owned()
            } else {
                host_id.to_owned()
            }
        });
    let offline = summary.is_some_and(|h| h.is_offline());
    let (offline_connection, next_retry_at) = if offline {
        (
            summary.map(|h| h.connection.clone()),
            summary.and_then(|h| h.next_retry_at),
        )
    } else {
        (None, None)
    };
    MachineMeta {
        is_local,
        machine_name,
        offline,
        offline_connection,
        next_retry_at,
    }
}

/// Groups `snapshot.projects` by machine/host ID, resolving display name and offline state from
/// `hosts` (falling back to `snapshot.host_summaries`). Local/primary machine is ordered first,
/// followed by remote machines sorted alphabetically by display name. Machines whose `build_project`
/// returns `None` for every project are omitted.
pub fn group_projects_by_machine<P, F>(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    mut build_project: F,
) -> Vec<MachineProjectGroup<P>>
where
    F: FnMut(&Project, &str) -> Option<P>,
{
    struct Bucket<P> {
        is_local: bool,
        section: MachineProjectGroup<P>,
    }

    let mut buckets: BTreeMap<String, Bucket<P>> = BTreeMap::new();
    for project in &snapshot.projects {
        let host_id = snapshot.host_of(&project.id);
        let meta = resolve_machine_meta(snapshot, hosts, host_id);

        let Some(item) = build_project(project, &meta.machine_name) else {
            continue;
        };
        buckets
            .entry(host_id.to_owned())
            .or_insert_with(|| Bucket {
                is_local: meta.is_local,
                section: MachineProjectGroup {
                    host_id: host_id.to_owned(),
                    machine_name: meta.machine_name,
                    offline: meta.offline,
                    offline_connection: meta.offline_connection,
                    next_retry_at: meta.next_retry_at,
                    projects: Vec::new(),
                },
            })
            .section
            .projects
            .push(item);
    }

    let mut ordered: Vec<Bucket<P>> = buckets.into_values().collect();
    ordered.sort_by(|a, b| {
        (!a.is_local)
            .cmp(&!b.is_local)
            .then_with(|| {
                a.section
                    .machine_name
                    .to_ascii_lowercase()
                    .cmp(&b.section.machine_name.to_ascii_lowercase())
            })
            .then_with(|| a.section.host_id.cmp(&b.section.host_id))
    });
    ordered.into_iter().map(|b| b.section).collect()
}

/// Returns `true` when `conn` represents a host explicitly disabled in Settings.
pub fn is_disabled_host_connection(conn: &HostConnectionState) -> bool {
    matches!(
        conn,
        HostConnectionState::Offline { error, .. } if error.trim().eq_ignore_ascii_case("disabled")
    )
}

/// Groups all known machines (`hosts`, `snapshot.host_summaries`, hosts referenced by
/// `snapshot.projects`, and any `extra_host_ids` such as General threads or in-flight creates,
/// falling back to `"local"` when no hosts exist) along with each machine's optional `General`
/// section and filtered `projects`. Disabled hosts from `hosts` are omitted unless already
/// present in `snapshot.host_summaries` (e.g. offline-cached) or referenced by projects/threads.
///
/// Local/primary machine is ordered first, followed by remote machines sorted alphabetically
/// (case-insensitive) by `machine_name`, tie-breaking by `host_id`. Machines whose `build_general`
/// returns `None` and whose filtered `projects` list is empty are omitted.
pub fn group_chat_machines<G, P, FG, FP>(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    extra_host_ids: impl IntoIterator<Item = String>,
    mut build_general: FG,
    mut build_project: FP,
) -> Vec<MachineChatGroup<G, P>>
where
    FG: FnMut(&str, &str) -> Option<G>,
    FP: FnMut(&Project, &str) -> Option<P>,
{
    struct Bucket<G, P> {
        is_local: bool,
        section: MachineChatGroup<G, P>,
    }

    let mut known_hosts: BTreeSet<String> = BTreeSet::new();
    for h in hosts {
        let id = h.id.trim();
        if !id.is_empty() && !is_disabled_host_connection(&h.connection) {
            known_hosts.insert(id.to_owned());
        }
    }
    for k in snapshot.client.host_summaries.keys() {
        let id = k.trim();
        if !id.is_empty() {
            known_hosts.insert(id.to_owned());
        }
    }
    let mut projects_by_host: BTreeMap<String, Vec<&Project>> = BTreeMap::new();
    for project in &snapshot.projects {
        let host_id = snapshot.host_of(&project.id).trim();
        if !host_id.is_empty() {
            known_hosts.insert(host_id.to_owned());
            projects_by_host
                .entry(host_id.to_owned())
                .or_default()
                .push(project);
        }
    }
    for raw in extra_host_ids {
        let id = raw.trim();
        if !id.is_empty() {
            known_hosts.insert(id.to_owned());
        }
    }
    if known_hosts.is_empty() {
        known_hosts.insert("local".to_owned());
    }

    let mut ordered: Vec<Bucket<G, P>> = Vec::with_capacity(known_hosts.len());
    for host_id in known_hosts {
        let meta = resolve_machine_meta(snapshot, hosts, &host_id);
        let general = build_general(&host_id, &meta.machine_name);
        let mut projects = Vec::new();
        if let Some(host_projects) = projects_by_host.remove(&host_id) {
            for project in host_projects {
                if let Some(item) = build_project(project, &meta.machine_name) {
                    projects.push(item);
                }
            }
        }
        if general.is_none() && projects.is_empty() {
            continue;
        }
        ordered.push(Bucket {
            is_local: meta.is_local,
            section: MachineChatGroup {
                host_id,
                machine_name: meta.machine_name,
                offline: meta.offline,
                offline_connection: meta.offline_connection,
                next_retry_at: meta.next_retry_at,
                general,
                projects,
            },
        });
    }

    ordered.sort_by(|a, b| {
        (!a.is_local)
            .cmp(&!b.is_local)
            .then_with(|| {
                a.section
                    .machine_name
                    .to_ascii_lowercase()
                    .cmp(&b.section.machine_name.to_ascii_lowercase())
            })
            .then_with(|| a.section.host_id.cmp(&b.section.host_id))
    });
    ordered.into_iter().map(|b| b.section).collect()
}

pub fn is_main_thread_id(thread_id: &str) -> bool {
    let bare = strip_host_prefix(thread_id);
    bare == MAIN_THREAD_ID || bare == LEGACY_CHIEF_THREAD_ID
}

pub fn is_main_bot_id(bot_id: &str) -> bool {
    let bare = strip_host_prefix(bot_id);
    bare == MAIN_BOT_ID || bare == LEGACY_CHIEF_BOT_ID
}

pub fn is_main_bot(bot: &Bot) -> bool {
    is_main_bot_id(&bot.id)
}

pub fn is_global_project(project_id: &str) -> bool {
    let bare = strip_host_prefix(project_id.trim());
    is_global_project_id(bare) || bare == "__global__"
}

pub fn conversation_project_id(thread: &ChatThreadSummary) -> Option<String> {
    if !thread.owner.is_conversation() {
        return None;
    }
    let raw = thread
        .owner
        .scope_id()
        .or(thread.scope_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match raw {
        None => Some(GLOBAL_PROJECT_ID.to_owned()),
        Some(id) if is_global_project(id) => Some(GLOBAL_PROJECT_ID.to_owned()),
        Some(id) => Some(id.to_owned()),
    }
}

pub fn bot_display_name(bot: &Bot) -> String {
    let raw = bot.name.trim();
    let name = raw.strip_prefix("* ").map(str::trim).unwrap_or(raw);
    if is_main_bot(bot) {
        if name.is_empty()
            || name.eq_ignore_ascii_case("chief")
            || name.eq_ignore_ascii_case("mentat")
        {
            "Bot".to_owned()
        } else {
            name.to_owned()
        }
    } else if name.is_empty() {
        format!("@{}", bot.slug)
    } else {
        name.to_owned()
    }
}

/// Returns the host ID of the current operating machine:
/// `"local"` when a local host is present (desktop), otherwise the first
/// connected remote host (or first host in the list) on remote-only/mobile clients.
pub fn operating_host_id(hosts: &[HostSummary], snapshot: &Snapshot) -> String {
    if hosts.iter().any(|h| h.is_local || h.id == "local") {
        return "local".to_owned();
    }
    if let Some(h) = hosts.iter().find(|h| !h.is_offline()) {
        return h.id.clone();
    }
    if let Some(h) = hosts.first() {
        return h.id.clone();
    }
    operating_host_id_from_snapshot(snapshot)
}

pub fn operating_host_id_from_snapshot(snapshot: &Snapshot) -> String {
    if snapshot.client.host_summaries.is_empty()
        || snapshot.client.host_summaries.contains_key("local")
        || snapshot.client.host_summaries.values().any(|h| h.is_local)
    {
        return "local".to_owned();
    }
    if let Some(h) = snapshot
        .client
        .host_summaries
        .values()
        .find(|h| !h.is_offline())
    {
        return h.id.clone();
    }
    snapshot
        .client
        .host_summaries
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "local".to_owned())
}

pub fn is_operating_host_main_bot(snapshot: &Snapshot, operating_host: &str, bot: &Bot) -> bool {
    is_main_bot(bot) && snapshot.host_of(&bot.id) == operating_host
}

/// Resolves human-readable machine display name for `host_id` from `hosts` / `snapshot.host_summaries`.
pub fn resolve_host_display_name(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    host_id: &str,
) -> String {
    resolve_machine_meta(snapshot, hosts, host_id).machine_name
}

/// Returns `true` when `host_id` is known offline in `hosts` or `snapshot.host_summaries`.
pub fn is_host_offline(snapshot: &Snapshot, hosts: &[HostSummary], host_id: &str) -> bool {
    resolve_machine_meta(snapshot, hosts, host_id).offline
}

/// Returns `true` when more than one distinct non-disabled host exists across `hosts`,
/// `snapshot.host_summaries`, or `snapshot.bots`.
pub fn is_multi_host_workspace(snapshot: &Snapshot, hosts: &[HostSummary]) -> bool {
    let mut distinct: BTreeSet<&str> = BTreeSet::new();
    for h in hosts {
        let id = h.id.trim();
        if !id.is_empty() && !is_disabled_host_connection(&h.connection) {
            distinct.insert(id);
        }
    }
    for id in snapshot.client.host_summaries.keys() {
        let id = id.trim();
        if !id.is_empty() {
            distinct.insert(id);
        }
    }
    for bot in &snapshot.bots {
        let id = snapshot.host_of(&bot.id).trim();
        if !id.is_empty() {
            distinct.insert(id);
        }
    }
    distinct.len() > 1
}

/// Returns all non-disabled candidate target hosts ordered consistently with `group_chat_machines`
/// (local first, then remote hosts sorted alphabetically by display name, tie-breaking by host ID).
pub fn ordered_target_hosts(snapshot: &Snapshot, hosts: &[HostSummary]) -> Vec<HostSummary> {
    let mut by_id: BTreeMap<String, HostSummary> = BTreeMap::new();
    for (id, summary) in &snapshot.client.host_summaries {
        let id = id.trim();
        if !id.is_empty() {
            by_id.insert(id.to_owned(), summary.clone());
        }
    }
    for h in hosts {
        let id = h.id.trim();
        if id.is_empty() {
            continue;
        }
        if is_disabled_host_connection(&h.connection)
            && !snapshot.client.host_summaries.contains_key(id)
        {
            continue;
        }
        by_id.insert(id.to_owned(), h.clone());
    }
    for bot in &snapshot.bots {
        let hid = snapshot.host_of(&bot.id).trim();
        if !hid.is_empty() && !by_id.contains_key(hid) {
            let meta = resolve_machine_meta(snapshot, hosts, hid);
            by_id.insert(
                hid.to_owned(),
                HostSummary {
                    id: hid.to_owned(),
                    name: meta.machine_name,
                    is_local: meta.is_local,
                    transport_label: if meta.is_local {
                        "local".to_owned()
                    } else {
                        "remote".to_owned()
                    },
                    endpoint_label: String::new(),
                    ssh_target: None,
                    server_id: None,
                    server_pubkey_fingerprint: None,
                    connection: meta
                        .offline_connection
                        .unwrap_or(HostConnectionState::Connected {
                            rtt_ms: 0,
                            api_version: 0,
                            version: String::new(),
                            platform: String::new(),
                        }),
                    active_agents: 0,
                    max_agents: 0,
                    project_count: 0,
                    reconnect_count: 0,
                    last_synced_at: None,
                    pending_mutations: 0,
                    sync_conflicts: 0,
                    next_retry_at: meta.next_retry_at,
                },
            );
        }
    }
    if by_id.is_empty() {
        let meta = resolve_machine_meta(snapshot, hosts, "local");
        by_id.insert(
            "local".to_owned(),
            HostSummary {
                id: "local".to_owned(),
                name: meta.machine_name,
                is_local: true,
                transport_label: "local".to_owned(),
                endpoint_label: String::new(),
                ssh_target: None,
                server_id: None,
                server_pubkey_fingerprint: None,
                connection: HostConnectionState::Connected {
                    rtt_ms: 0,
                    api_version: 0,
                    version: String::new(),
                    platform: String::new(),
                },
                active_agents: 0,
                max_agents: 0,
                project_count: 0,
                reconnect_count: 0,
                last_synced_at: None,
                pending_mutations: 0,
                sync_conflicts: 0,
                next_retry_at: None,
            },
        );
    }
    let mut ordered: Vec<HostSummary> = by_id.into_values().collect();
    ordered.sort_by(|a, b| {
        let a_local = a.is_local || a.id == "local";
        let b_local = b.is_local || b.id == "local";
        (!a_local)
            .cmp(&!b_local)
            .then_with(|| {
                a.name
                    .trim()
                    .to_ascii_lowercase()
                    .cmp(&b.name.trim().to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    ordered
}

/// Returns `true` when `bot.name` has been customized beyond default names (`""`, `"Bot"`, `"Main"`,
/// `"Mentat"`, `"Chief"`, case-insensitive, ignoring optional leading `"* "`).
pub fn bot_has_custom_name(bot: &Bot) -> bool {
    let raw = bot.name.trim();
    let name = raw.strip_prefix("* ").map(str::trim).unwrap_or(raw);
    !name.is_empty()
        && !name.eq_ignore_ascii_case("bot")
        && !name.eq_ignore_ascii_case("main")
        && !name.eq_ignore_ascii_case("mentat")
        && !name.eq_ignore_ascii_case("chief")
}

fn bot_id_matches_bare(candidate_bot_id: &str, bare_bot_id: &str) -> bool {
    let cand_bare = strip_host_prefix(candidate_bot_id.trim());
    let target_bare = strip_host_prefix(bare_bot_id.trim());
    if cand_bare.is_empty() || target_bare.is_empty() {
        return false;
    }
    cand_bare == target_bare || (is_main_bot_id(cand_bare) && is_main_bot_id(target_bare))
}

pub(super) fn entity_host_with_fallback<'a>(
    snapshot: &'a Snapshot,
    entity_id: &str,
    fallback_refs: &[&str],
) -> &'a str {
    if let Some(primary) = snapshot.client.resolve_host(entity_id) {
        return primary;
    }
    for reference in fallback_refs {
        let trimmed = reference.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ref_host = snapshot.host_of(trimmed);
        if ref_host != "local" {
            return ref_host;
        }
    }
    "local"
}

/// Resolves the owning host ID of a `PendingAction` (preferring explicit non-local `action.host_id`,
/// then `entity_hosts` / qualified prefix on `action.id`, `action.thread_id`, or `action.bot_id`).
pub fn pending_action_host<'a>(snapshot: &'a Snapshot, action: &'a PendingAction) -> &'a str {
    let explicit = action.host_id.trim();
    if !explicit.is_empty() && explicit != "local" {
        return explicit;
    }
    let by_id = snapshot.host_of(&action.id);
    if by_id != "local" {
        return by_id;
    }
    let tid = action.thread_id.trim();
    if !tid.is_empty() {
        let by_thread = snapshot.host_of(tid);
        if by_thread != "local" {
            return by_thread;
        }
    }
    if let Some(bid) = action
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let by_bot = snapshot.host_of(bid);
        if by_bot != "local" {
            return by_bot;
        }
    }
    if !explicit.is_empty() {
        explicit
    } else {
        "local"
    }
}

/// Host-scoped check: whether `account` belongs to `host_id`.
pub fn channel_account_belongs_to_host(
    snapshot: &Snapshot,
    account: &canban_types::ChannelAccountSummary,
    host_id: &str,
) -> bool {
    entity_host_with_fallback(snapshot, &account.id, &[&account.default_bot_id]) == host_id
}

/// Host-scoped check: whether `binding` belongs to `host_id`.
pub fn channel_binding_belongs_to_host(
    snapshot: &Snapshot,
    binding: &canban_types::ChannelBinding,
    host_id: &str,
) -> bool {
    entity_host_with_fallback(
        snapshot,
        &binding.id,
        &[&binding.bot_id, &binding.account_id],
    ) == host_id
}

/// Host-scoped check: whether `pairing` belongs to `host_id`.
pub fn channel_pairing_belongs_to_host(
    snapshot: &Snapshot,
    pairing: &canban_types::PairingRequest,
    host_id: &str,
) -> bool {
    entity_host_with_fallback(snapshot, &pairing.id, &[&pairing.account_id]) == host_id
}

/// Host-scoped check: whether `binding` targets `(host_id, bare_bot_id)` on that same host.
pub fn channel_binding_matches_bot(
    snapshot: &Snapshot,
    binding: &canban_types::ChannelBinding,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    channel_binding_belongs_to_host(snapshot, binding, host_id)
        && bot_id_matches_bare(&binding.bot_id, bare_bot_id)
}

/// Host-scoped check: whether `account`'s `default_bot_id` targets `(host_id, bare_bot_id)` on that same host.
pub fn channel_account_matches_bot(
    snapshot: &Snapshot,
    account: &canban_types::ChannelAccountSummary,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    channel_account_belongs_to_host(snapshot, account, host_id)
        && bot_id_matches_bare(&account.default_bot_id, bare_bot_id)
}

/// Host-scoped check: whether non-archived external channel `thread` is bound to `(host_id, bare_bot_id)` on that same host.
pub fn external_thread_matches_bot(
    snapshot: &Snapshot,
    thread: &ChatThreadSummary,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    if thread.archived {
        return false;
    }
    let Some(ext) = thread.external_channel.as_ref() else {
        return false;
    };
    let thread_host = entity_host_with_fallback(snapshot, &thread.id, &[&ext.bound_bot_id]);
    thread_host == host_id && bot_id_matches_bare(&ext.bound_bot_id, bare_bot_id)
}

/// Host-scoped check: whether `schedule` belongs to `(host_id, bare_bot_id)` on that same host.
pub fn bot_schedule_matches_bot(
    snapshot: &Snapshot,
    schedule: &canban_types::BotSchedule,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    let sched_host = entity_host_with_fallback(snapshot, &schedule.id, &[&schedule.bot_id]);
    sched_host == host_id && bot_id_matches_bare(&schedule.bot_id, bare_bot_id)
}

/// Host-scoped check: whether an open `PendingAction` belongs to the given bot on `host_id`.
/// Prevents remote `"main"` approvals / `channel_pairing` actions from leaking onto `"local"`'s main bot (and vice versa).
pub fn pending_action_matches_bot(
    snapshot: &Snapshot,
    action: &PendingAction,
    host_id: &str,
    bare_bot_id: &str,
    bot_tid: &str,
    is_main: bool,
) -> bool {
    if !action.status.is_open() {
        return false;
    }
    if pending_action_host(snapshot, action) != host_id {
        return false;
    }
    let tid = action.thread_id.trim();
    if !tid.is_empty() && tid == bot_tid {
        return true;
    }
    let targets_other_bot = action
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|bid| !bot_id_matches_bare(bid, bare_bot_id));
    if targets_other_bot {
        return false;
    }
    if is_main {
        action.kind == "channel_pairing" || tid.is_empty() || is_main_thread_id(tid)
    } else {
        action
            .bot_id
            .as_deref()
            .is_some_and(|bid| bot_id_matches_bare(bid, bare_bot_id))
            && (tid.is_empty()
                || strip_host_prefix(tid) == bot_thread_id(strip_host_prefix(bare_bot_id))
                || action.kind == "channel_pairing")
    }
}

/// Host-scoped check: whether `selected_thread` corresponds to the bot row `(bot_thread_id, bot_host, is_main)`.
/// Selecting `"local"`'s main bot NEVER highlights a remote host's main bot (and vice versa).
pub fn thread_matches_bot(
    snapshot: &Snapshot,
    selected_thread: &str,
    bot_tid: &str,
    bot_host: &str,
    is_main: bool,
) -> bool {
    let selected = selected_thread.trim();
    if selected.is_empty() {
        return false;
    }
    if selected == bot_tid {
        return true;
    }
    let selected_host = if let Some((h, _)) = canban_types::split_qualified_host_id(selected) {
        h.to_owned()
    } else if snapshot.client.entity_hosts.contains_key(selected)
        || snapshot.chat_threads.iter().any(|t| t.id == selected)
    {
        snapshot.host_of(selected).to_owned()
    } else {
        operating_host_id_from_snapshot(snapshot)
    };
    if selected_host != bot_host {
        return false;
    }
    if is_main {
        is_main_thread_id(selected)
    } else {
        strip_host_prefix(selected) == strip_host_prefix(bot_tid)
    }
}

/// Pure visibility & noise-reduction classifier for Option A (Top-level aggregated BOTS).
///
/// Always primary (`true`):
/// 1. Operating host's `Main` bot.
/// 2. Any non-builtin / custom bot on ANY host.
/// 3. Any non-operating-host `Main` bot that is active/meaningful on that same host:
///    - customized name,
///    - enabled `ChannelBinding` or enabled `ChannelAccountSummary` (`default_bot_id`),
///    - non-archived external channel thread bound to it,
///    - enabled `BotSchedule`,
///    - main thread has `last_message_at > 0`, `unread_count > 0`, `has_unread_error`, active `AcpSession` / orchestration, or an open `PendingAction`,
///    - currently `selected_thread`.
pub fn bot_is_primary_visible(
    snapshot: &Snapshot,
    operating_host: &str,
    bot: &Bot,
    selected_thread: &str,
) -> bool {
    let is_main = is_main_bot(bot);
    let bot_host = snapshot.host_of(&bot.id);
    if is_main && bot_host == operating_host {
        return true;
    }
    if !bot.builtin && !is_main {
        return true;
    }
    if bot_has_custom_name(bot) {
        return true;
    }
    let bare_bot_id = strip_host_prefix(&bot.id);
    let main_tid = find_bot_primary_thread_id(snapshot, bot);
    if thread_matches_bot(snapshot, selected_thread, &main_tid, bot_host, is_main) {
        return true;
    }
    if snapshot
        .channel_bindings
        .iter()
        .any(|b| b.enabled && channel_binding_matches_bot(snapshot, b, bot_host, bare_bot_id))
    {
        return true;
    }
    if snapshot
        .channel_accounts
        .iter()
        .any(|a| a.enabled && channel_account_matches_bot(snapshot, a, bot_host, bare_bot_id))
    {
        return true;
    }
    if snapshot
        .chat_threads
        .iter()
        .any(|t| external_thread_matches_bot(snapshot, t, bot_host, bare_bot_id))
    {
        return true;
    }
    if snapshot
        .bot_schedules
        .iter()
        .any(|sc| sc.enabled && bot_schedule_matches_bot(snapshot, sc, bot_host, bare_bot_id))
    {
        return true;
    }
    if let Some(t) = find_bot_primary_thread(snapshot, bot) {
        let has_active_orch = t.active_orchestration.as_ref().is_some_and(|o| {
            o.active_subagents > 0 || o.swarm_working > 0 || o.waiting_permission_count > 0
        });
        if t.last_message_at > 0
            || t.unread_count > 0
            || t.has_unread_error
            || t.active_acp_state.is_some_and(AcpSessionState::is_active)
            || has_active_orch
        {
            return true;
        }
    }
    if snapshot
        .acp_sessions
        .iter()
        .any(|s| s.thread_id == main_tid && s.state.is_active())
    {
        return true;
    }
    if snapshot
        .pending_actions
        .iter()
        .any(|a| pending_action_matches_bot(snapshot, a, bot_host, bare_bot_id, &main_tid, is_main))
    {
        return true;
    }
    false
}

/// Shared multi-host projected Bot row consumed by Desktop sidebar, Mobile `BOTS` list, and DST.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedBot {
    pub bot: Bot,
    pub bot_id: String,
    pub bare_bot_id: String,
    pub thread_id: String,
    pub display_name: String,
    pub is_main: bool,
    pub is_operating_host: bool,
    pub host_id: String,
    pub host_name: String,
    pub host_offline: bool,
    pub primary: bool,
}

/// Aggregated multi-host Bot projection split into directly visible (`primary`) bots
/// and collapsed idle remote default `Main` bots (`other_host_bots`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MultihostBotsProjection {
    pub operating_host: String,
    pub is_multi_host: bool,
    pub primary: Vec<ProjectedBot>,
    pub other_host_bots: Vec<ProjectedBot>,
}

/// Pure, deterministic collector projecting ALL bots across all hosts in `snapshot` + `hosts`
/// into Option A (`primary` vs `other_host_bots`).
pub fn collect_multihost_bots(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    selected_thread: &str,
) -> MultihostBotsProjection {
    let operating_host = operating_host_id(hosts, snapshot);
    let is_multi_host = is_multi_host_workspace(snapshot, hosts);

    let mut primary: Vec<(bool, ProjectedBot)> = Vec::new();
    let mut other_host_bots: Vec<(bool, ProjectedBot)> = Vec::new();

    for bot in &snapshot.bots {
        let host_id = snapshot.host_of(&bot.id).to_owned();
        let meta = resolve_machine_meta(snapshot, hosts, &host_id);
        let is_main = is_main_bot(bot);
        let is_operating_host = host_id == operating_host;
        let is_primary = bot_is_primary_visible(snapshot, &operating_host, bot, selected_thread);
        let projected = ProjectedBot {
            bot: bot.clone(),
            bot_id: bot.id.clone(),
            bare_bot_id: strip_host_prefix(&bot.id).to_owned(),
            thread_id: find_bot_primary_thread_id(snapshot, bot),
            display_name: bot_display_name(bot),
            is_main,
            is_operating_host,
            host_id,
            host_name: meta.machine_name,
            host_offline: meta.offline,
            primary: is_primary,
        };
        if is_primary {
            primary.push((meta.is_local, projected));
        } else {
            other_host_bots.push((meta.is_local, projected));
        }
    }

    primary.sort_by(|(a_local, a), (b_local, b)| {
        let a_tier: u8 = if a.is_main && a.is_operating_host {
            0
        } else if a.is_main {
            1
        } else {
            2
        };
        let b_tier: u8 = if b.is_main && b.is_operating_host {
            0
        } else if b.is_main {
            1
        } else {
            2
        };
        a_tier
            .cmp(&b_tier)
            .then_with(|| {
                if a_tier == 1 {
                    // Promoted remote Main bots ordered deterministically by machine order.
                    (!*a_local)
                        .cmp(&!*b_local)
                        .then_with(|| {
                            a.host_name
                                .to_ascii_lowercase()
                                .cmp(&b.host_name.to_ascii_lowercase())
                        })
                        .then_with(|| a.host_id.cmp(&b.host_id))
                } else {
                    a.display_name
                        .to_ascii_lowercase()
                        .cmp(&b.display_name.to_ascii_lowercase())
                        .then_with(|| a.bot.created_at.cmp(&b.bot.created_at))
                        .then_with(|| (!*a_local).cmp(&!*b_local))
                        .then_with(|| {
                            a.host_name
                                .to_ascii_lowercase()
                                .cmp(&b.host_name.to_ascii_lowercase())
                        })
                        .then_with(|| a.host_id.cmp(&b.host_id))
                }
            })
            .then_with(|| a.bot_id.cmp(&b.bot_id))
    });

    other_host_bots.sort_by(|(a_local, a), (b_local, b)| {
        (!*a_local)
            .cmp(&!*b_local)
            .then_with(|| {
                a.host_name
                    .to_ascii_lowercase()
                    .cmp(&b.host_name.to_ascii_lowercase())
            })
            .then_with(|| a.host_id.cmp(&b.host_id))
            .then_with(|| a.bot_id.cmp(&b.bot_id))
    });

    MultihostBotsProjection {
        operating_host,
        is_multi_host,
        primary: primary.into_iter().map(|(_, p)| p).collect(),
        other_host_bots: other_host_bots.into_iter().map(|(_, p)| p).collect(),
    }
}

pub fn main_display_name(snapshot: &Snapshot) -> String {
    let op_host = operating_host_id_from_snapshot(snapshot);
    snapshot
        .bots
        .iter()
        .find(|b| is_operating_host_main_bot(snapshot, &op_host, b))
        .map(bot_display_name)
        .unwrap_or_else(|| "Bot".to_owned())
}

pub(crate) fn channel_platform_icon(
    platform: canban_types::ChannelPlatform,
) -> canban_ui_kit::Icon {
    match platform {
        canban_types::ChannelPlatform::Telegram => canban_ui_kit::Icon::Telegram,
        canban_types::ChannelPlatform::Discord => canban_ui_kit::Icon::Discord,
        canban_types::ChannelPlatform::Slack => canban_ui_kit::Icon::Slack,
        canban_types::ChannelPlatform::Feishu => canban_ui_kit::Icon::Feishu,
    }
}

/// Resolves the primary `Main` bot thread ID for a specific `host_id`.
/// Returns `"thread:bot:main"` for `"local"` or `<host_id>::thread:bot:main` / matching thread on that host.
pub fn find_main_thread_id_for_host(snapshot: &Snapshot, host_id: &str) -> String {
    let target_host = {
        let h = host_id.trim();
        if h.is_empty() { "local" } else { h }
    };
    snapshot
        .chat_threads
        .iter()
        .find(|t| {
            !t.archived
                && t.external_channel.is_none()
                && snapshot.host_of(&t.id) == target_host
                && (is_main_thread_id(&t.id)
                    || (matches!(t.owner, ThreadOwner::Bot { .. })
                        && t.bot_id.as_deref().is_some_and(is_main_bot_id)))
        })
        .or_else(|| {
            snapshot.chat_threads.iter().find(|t| {
                t.external_channel.is_none()
                    && snapshot.host_of(&t.id) == target_host
                    && (t.bot_id.as_deref().is_some_and(is_main_bot_id) || is_main_thread_id(&t.id))
            })
        })
        .map(|t| t.id.clone())
        .unwrap_or_else(|| {
            if target_host == "local" {
                MAIN_THREAD_ID.to_owned()
            } else {
                canban_types::qualify_host_id(target_host, MAIN_THREAD_ID)
            }
        })
}

pub fn find_main_thread_id(snapshot: &Snapshot) -> String {
    let op_host = operating_host_id_from_snapshot(snapshot);
    find_main_thread_id_for_host(snapshot, &op_host)
}

/// Finds the primary non-external `ChatThreadSummary` owned by `bot` strictly on `bot`'s host.
pub fn find_bot_primary_thread<'a>(
    snapshot: &'a Snapshot,
    bot: &Bot,
) -> Option<&'a ChatThreadSummary> {
    let bot_host = snapshot.host_of(&bot.id);
    if is_main_bot(bot) {
        return snapshot.chat_threads.iter().find(|t| {
            !t.archived
                && t.external_channel.is_none()
                && snapshot.host_of(&t.id) == bot_host
                && (is_main_thread_id(&t.id)
                    || (matches!(t.owner, ThreadOwner::Bot { .. })
                        && t.bot_id.as_deref().is_some_and(is_main_bot_id)))
        });
    }
    let bare_bot_id = strip_host_prefix(&bot.id);
    let expected_tid = fallback_bot_thread_id(&bot.id);
    let expected_bare_tid = bot_thread_id(bare_bot_id);
    snapshot.chat_threads.iter().find(|t| {
        !t.archived
            && t.external_channel.is_none()
            && snapshot.host_of(&t.id) == bot_host
            && (t.id == expected_tid
                || strip_host_prefix(&t.id) == expected_bare_tid
                || t.bot_id
                    .as_deref()
                    .is_some_and(|bid| bid == bot.id || bot_id_matches_bare(bid, bare_bot_id))
                || matches!(
                    &t.owner,
                    ThreadOwner::Bot { bot_id: bid }
                        if bid == &bot.id || bot_id_matches_bare(bid, bare_bot_id)
                ))
    })
}

/// Resolves the primary thread ID for `bot` strictly on `bot`'s host, with deterministic fallback.
pub fn find_bot_primary_thread_id(snapshot: &Snapshot, bot: &Bot) -> String {
    if let Some(t) = find_bot_primary_thread(snapshot, bot) {
        return t.id.clone();
    }
    let bot_host = snapshot.host_of(&bot.id);
    if is_main_bot(bot) {
        find_main_thread_id_for_host(snapshot, bot_host)
    } else {
        fallback_bot_thread_id(&bot.id)
    }
}

pub fn strip_host_prefix(id: &str) -> &str {
    canban_types::unqualified_entity_id(id)
}

/// Builds a fallback primary thread ID for a Bot, preserving any host prefix (`<host>::`).
pub fn fallback_bot_thread_id(bot_id: &str) -> String {
    match canban_types::split_qualified_host_id(bot_id) {
        Some((host, raw)) => canban_types::qualify_host_id(host, &bot_thread_id(raw)),
        None => bot_thread_id(bot_id),
    }
}

pub fn bot_for_thread(snapshot: &Snapshot, thread_id: &str) -> Option<Bot> {
    if let Some(summary) = snapshot.chat_threads.iter().find(|t| t.id == thread_id) {
        let thread_host = snapshot.host_of(&summary.id);
        if let Some(bot_id) = summary.bot_id.as_deref()
            && let Some(bot) = snapshot
                .bots
                .iter()
                .find(|b| {
                    snapshot.host_of(&b.id) == thread_host
                        && (b.id == bot_id || bot_id_matches_bare(&b.id, bot_id))
                })
                .or_else(|| snapshot.bots.iter().find(|b| b.id == bot_id))
        {
            return Some(bot.clone());
        }
        if let Some(ext) = summary.external_channel.as_ref()
            && !ext.bound_bot_id.is_empty()
            && let Some(bot) = snapshot
                .bots
                .iter()
                .find(|b| {
                    snapshot.host_of(&b.id) == thread_host
                        && (b.id == ext.bound_bot_id
                            || bot_id_matches_bare(&b.id, &ext.bound_bot_id))
                })
                .or_else(|| {
                    snapshot.bots.iter().find(|b| {
                        b.id == ext.bound_bot_id
                            || strip_host_prefix(&b.id) == strip_host_prefix(&ext.bound_bot_id)
                    })
                })
        {
            return Some(bot.clone());
        }
    }
    if is_main_thread_id(thread_id) {
        let target_host = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h.to_owned())
            .unwrap_or_else(|| {
                snapshot
                    .client
                    .resolve_host(thread_id)
                    .map(str::to_owned)
                    .unwrap_or_else(|| operating_host_id_from_snapshot(snapshot))
            });
        return snapshot
            .bots
            .iter()
            .find(|b| is_main_bot(b) && snapshot.host_of(&b.id) == target_host)
            .cloned();
    }
    let thread_host = canban_types::split_qualified_host_id(thread_id)
        .map(|(h, _)| h)
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| snapshot.host_of(thread_id));
    snapshot
        .bots
        .iter()
        .find(|b| {
            let bot_host = canban_types::split_qualified_host_id(&b.id)
                .map(|(h, _)| h)
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| snapshot.host_of(&b.id));
            !is_main_bot(b)
                && bot_host == thread_host
                && strip_host_prefix(thread_id) == bot_thread_id(strip_host_prefix(&b.id))
        })
        .cloned()
}

pub fn thread_is_streaming(snapshot: &Snapshot, thread_id: &str, messages: &[ChatMessage]) -> bool {
    let summary_active = snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .and_then(|t| t.active_acp_state)
        .is_some_and(AcpSessionState::is_active);
    let session_active = snapshot
        .acp_sessions
        .iter()
        .any(|s| s.thread_id == thread_id && s.state.is_active());
    let msg_streaming = messages
        .iter()
        .any(|m| m.status == ChatMessageStatus::Streaming);
    summary_active || session_active || msg_streaming
}

/// Whether a `ChatContentPart::Subagent` status string represents a terminal or inactive state.
pub fn is_subagent_terminal(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "done"
            | "ok"
            | "failed"
            | "error"
            | "cancelled"
            | "canceled"
            | "interrupted"
            | "stopped"
            | "delegated"
    )
}

/// Active ACP session state for `thread_id`, preferring live `acp_sessions` over thread summary
/// and prioritizing `WaitingPermission` when any active session awaits approval.
pub fn thread_active_acp_state(snapshot: &Snapshot, thread_id: &str) -> Option<AcpSessionState> {
    let mut from_sessions: Option<AcpSessionState> = None;
    for session in &snapshot.acp_sessions {
        if session.thread_id == thread_id && session.state.is_active() {
            if session.state == AcpSessionState::WaitingPermission {
                return Some(AcpSessionState::WaitingPermission);
            }
            if from_sessions.is_none() {
                from_sessions = Some(session.state);
            }
        }
    }
    let from_thread = snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .and_then(|t| t.active_acp_state)
        .filter(|s| s.is_active());
    if from_thread == Some(AcpSessionState::WaitingPermission) {
        return Some(AcpSessionState::WaitingPermission);
    }
    from_sessions.or(from_thread)
}

/// Whether a `ChatContentPart::ToolCall` status represents a finished tool invocation.
pub fn is_tool_call_done(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "done"
            | "ok"
            | "succeeded"
            | "failed"
            | "error"
            | "canceled"
            | "cancelled"
            | "interrupted"
            | "stopped"
    )
}

/// Resolve the effective status of a tool call given whether its parent message is still streaming.
///
/// Terminal messages (`Completed` / `Failed` / `Interrupted`) may retain an orphaned in-progress
/// tool status when a stream ends early; normalize those to `"interrupted"` so UI never renders
/// forever-pulsing active indicators.
pub fn effective_tool_call_status(status: &str, msg_is_streaming: bool) -> &str {
    if !msg_is_streaming && !is_tool_call_done(status) {
        "interrupted"
    } else {
        status
    }
}

/// Whether a `ChatContentPart::ToolCall` status represents a failed or cancelled tool invocation.
pub fn is_tool_call_failed(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "failed" | "error" | "canceled" | "cancelled"
    )
}

/// Whether a tool name is an outcome-report card tool rendered outside activity groups.
pub fn is_outcome_report_tool(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("canban_report_outcome")
        || trimmed.to_ascii_lowercase().ends_with("report_outcome")
}

/// Whether a content part belongs to a collapsible tool/thinking activity slice.
pub fn is_tool_activity_part(part: &ChatContentPart) -> bool {
    match part {
        ChatContentPart::ToolCall { name, .. } => !is_outcome_report_tool(name),
        ChatContentPart::Thinking { .. } => true,
        ChatContentPart::Text { text } => text.trim().is_empty(),
        _ => false,
    }
}

/// Pure collapsed summary projection for a contiguous tool-call activity group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGroupSummary {
    pub tool_count: usize,
    pub failed_count: usize,
    /// True when the final tool call in this group failed (governs error vs success visual style).
    pub last_tool_failed: bool,
    pub has_in_progress_tool: bool,
    pub is_active: bool,
    pub label: String,
}

/// Summarize a contiguous tool-call activity slice for Desktop & Mobile collapsed headers.
///
/// Always uses stable count-based copy (`Running 1 tool`, `Running N tools`, `Ran 1 tool`,
/// `Ran N tools`, `Ran 1 tool (1 failed)`, `Ran N tools (K failed)`) and never flashes
/// individual tool/command names in the collapsed summary. When `msg_is_streaming` is `false`,
/// orphaned in-progress tools never keep the group stuck in an active `Running` state.
/// Visual failure styling is governed by `last_tool_failed`, while `label` still reports
/// `({failed_count} failed)` whenever any earlier tool failed.
pub fn summarize_tool_call_group(
    parts: &[ChatContentPart],
    msg_is_streaming: bool,
    trailing_in_streaming_msg: bool,
) -> ToolGroupSummary {
    let mut tool_count = 0usize;
    let mut failed_count = 0usize;
    let mut last_tool_failed = false;
    let mut has_in_progress_tool = false;
    for part in parts {
        if let ChatContentPart::ToolCall { name, status, .. } = part
            && !is_outcome_report_tool(name)
        {
            tool_count += 1;
            let effective = effective_tool_call_status(status, msg_is_streaming);
            if !is_tool_call_done(effective) {
                has_in_progress_tool = true;
            }
            let failed = is_tool_call_failed(effective);
            if failed {
                failed_count += 1;
            }
            last_tool_failed = failed;
        }
    }
    let is_active =
        msg_is_streaming && tool_count > 0 && (has_in_progress_tool || trailing_in_streaming_msg);
    let noun = if tool_count == 1 { "tool" } else { "tools" };
    let label = if is_active {
        format!("Running {tool_count} {noun}")
    } else if failed_count > 0 {
        format!("Ran {tool_count} {noun} ({failed_count} failed)")
    } else {
        format!("Ran {tool_count} {noun}")
    };
    ToolGroupSummary {
        tool_count,
        failed_count,
        last_tool_failed,
        has_in_progress_tool,
        is_active,
        label,
    }
}

/// Whether `msg` is still streaming and its trailing activity slice is a tool-call group.
///
/// While true, the trailing tool group holds its active `Running N tools` state across brief
/// inter-tool gaps and suppresses redundant bottom streaming indicators (`Thinking…`).
pub fn is_trailing_tool_group_active(msg: &ChatMessage) -> bool {
    if msg.status != ChatMessageStatus::Streaming || msg.parts.is_empty() {
        return false;
    }
    let mut start = msg.parts.len();
    while start > 0 && is_tool_activity_part(&msg.parts[start - 1]) {
        start -= 1;
    }
    msg.parts[start..].iter().any(
        |p| matches!(p, ChatContentPart::ToolCall { name, .. } if !is_outcome_report_tool(name)),
    )
}

/// Derive the live streaming phase label for an in-flight assistant message.
pub fn streaming_phase_for_message(msg: &ChatMessage) -> String {
    let msg_is_streaming = msg.status == ChatMessageStatus::Streaming;
    let active_subagent = msg.parts.iter().rev().find_map(|part| match part {
        ChatContentPart::Subagent { role, status, .. } if !is_subagent_terminal(status) => {
            let name = role.split_whitespace().collect::<Vec<_>>().join(" ");
            Some(if name.is_empty() {
                "Running subagent…".to_owned()
            } else {
                format!("Running {name}…")
            })
        }
        ChatContentPart::SwarmAnchor { status, .. }
            if canban_types::SwarmStatus::from_str_lossy(status).is_active() =>
        {
            Some("Waiting for swarm…".to_owned())
        }
        _ => None,
    });
    if is_trailing_tool_group_active(msg) {
        return "Running tools…".to_owned();
    }
    match msg.parts.last() {
        Some(ChatContentPart::ActionCard(card))
            if matches!(
                card.status.trim().to_ascii_lowercase().as_str(),
                "" | "open" | "pending"
            ) =>
        {
            "Awaiting approval".to_owned()
        }
        Some(ChatContentPart::Subagent { role, status, .. }) if !is_subagent_terminal(status) => {
            let name = role.split_whitespace().collect::<Vec<_>>().join(" ");
            if name.is_empty() {
                "Running subagent…".to_owned()
            } else {
                format!("Running {name}…")
            }
        }
        Some(ChatContentPart::ToolCall { status, .. })
            if !is_tool_call_done(effective_tool_call_status(status, msg_is_streaming)) =>
        {
            "Running tools…".to_owned()
        }
        Some(ChatContentPart::Thinking { .. }) => {
            active_subagent.unwrap_or_else(|| "Thinking…".to_owned())
        }
        Some(ChatContentPart::Text { text }) if !text.trim().is_empty() => "Writing…".to_owned(),
        _ => active_subagent.unwrap_or_else(|| "Thinking…".to_owned()),
    }
}

/// Derive the live streaming phase (`Thinking…`, `Awaiting approval`, `Running tools…`, `Running <role>…`, `Waiting for swarm…`, `Writing…`) and start timestamp.
pub fn streaming_phase_and_start(
    snapshot: &Snapshot,
    thread_id: &str,
    messages: &[ChatMessage],
) -> Option<(String, u64)> {
    if !thread_is_streaming(snapshot, thread_id, messages) {
        return None;
    }
    let active_acp_state = thread_active_acp_state(snapshot, thread_id);
    let streaming_msg = messages
        .iter()
        .rev()
        .find(|m| m.status == ChatMessageStatus::Streaming);
    let phase = match active_acp_state {
        Some(AcpSessionState::WaitingPermission) => "Awaiting approval".to_owned(),
        Some(AcpSessionState::Starting) if streaming_msg.is_none() => "Starting…".to_owned(),
        _ => streaming_msg
            .map(streaming_phase_for_message)
            .unwrap_or_else(|| "Thinking…".to_owned()),
    };
    let started_at = streaming_msg
        .map(|m| m.created_at)
        .filter(|&ts| ts > 0)
        .or_else(|| {
            snapshot
                .acp_sessions
                .iter()
                .find(|s| s.thread_id == thread_id && s.state.is_active())
                .map(|s| s.created_at)
        })
        .unwrap_or(0);
    Some((phase, started_at))
}

pub fn format_elapsed_streaming(started_at_ms: u64, now_ms: u64) -> String {
    if started_at_ms == 0 || now_ms <= started_at_ms {
        return "0.0s".to_owned();
    }
    let elapsed_ms = now_ms.saturating_sub(started_at_ms);
    if elapsed_ms < 60_000 {
        format!("{:.1}s", elapsed_ms as f64 / 1000.0)
    } else {
        let secs = elapsed_ms / 1000;
        let mins = secs / 60;
        let rem = secs % 60;
        format!("{mins}m {rem}s")
    }
}

pub fn format_message_timestamp(ts_ms: u64, now_ms: u64) -> String {
    if ts_ms == 0 {
        return String::new();
    }
    let elapsed_secs = now_ms.saturating_sub(ts_ms) / 1000;
    if elapsed_secs < 45 {
        "now".to_owned()
    } else if elapsed_secs < 3600 {
        format!("{}m ago", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("{}h ago", elapsed_secs / 3600)
    } else {
        format!("{}d ago", elapsed_secs / 86_400)
    }
}

pub fn extract_message_copy_text(msg: &ChatMessage) -> String {
    let mut chunks = Vec::new();
    for part in &msg.parts {
        match part {
            ChatContentPart::Text { text } if !text.trim().is_empty() => {
                chunks.push(text.clone());
            }
            ChatContentPart::RichEmbed(e) if !e.title.trim().is_empty() => {
                chunks.push(e.title.clone());
            }
            ChatContentPart::ActionCard(c) if !c.title.trim().is_empty() => {
                if c.body.trim().is_empty() {
                    chunks.push(c.title.clone());
                } else {
                    chunks.push(format!("{}\n{}", c.title, c.body));
                }
            }
            _ => {}
        }
    }
    chunks.join("\n\n")
}

pub fn resolve_card_thread_id(snapshot: &Snapshot, card_id: &str) -> String {
    let card_host = snapshot.card_host(card_id);
    let expected = match canban_types::split_qualified_host_id(card_id) {
        Some((host, raw)) => canban_types::qualify_host_id(host, &format!("thread:card:{raw}")),
        None => format!("thread:card:{card_id}"),
    };
    snapshot
        .chat_threads
        .iter()
        .find(|t| {
            let thread_host = snapshot.host_of(&t.id);
            if thread_host != card_host {
                return false;
            }
            t.id == expected
                || (t.owner.owner_kind() == "card"
                    && (t.owner.owner_id() == card_id
                        || canban_types::qualify_host_id(thread_host, t.owner.owner_id())
                            == card_id))
        })
        .map(|t| t.id.clone())
        .unwrap_or(expected)
}

pub fn card_id_for_thread(snapshot: &Snapshot, thread_id: &str) -> Option<String> {
    if let Some(t) = snapshot.chat_threads.iter().find(|t| t.id == thread_id)
        && let ThreadOwner::Resource(r) = &t.owner
        && r.kind == "card"
    {
        let thread_host = snapshot.host_of(&t.id);
        if let Some((host, _)) = canban_types::split_qualified_host_id(thread_id) {
            let qualified = canban_types::qualify_host_id(host, &r.id);
            if snapshot
                .cards
                .iter()
                .any(|c| c.id == qualified && snapshot.card_host(&c.id) == host)
            {
                return Some(qualified);
            }
            if snapshot
                .cards
                .iter()
                .any(|c| c.id == r.id && snapshot.card_host(&c.id) == host)
            {
                return Some(r.id.clone());
            }
            return Some(qualified);
        }
        if snapshot
            .cards
            .iter()
            .any(|c| c.id == r.id && snapshot.card_host(&c.id) == thread_host)
        {
            return Some(r.id.clone());
        }
        if !thread_host.is_empty() && thread_host != "local" {
            let qualified = canban_types::qualify_host_id(thread_host, &r.id);
            if snapshot
                .cards
                .iter()
                .any(|c| c.id == qualified && snapshot.card_host(&c.id) == thread_host)
            {
                return Some(qualified);
            }
            return Some(qualified);
        }
        return Some(r.id.clone());
    }
    let bare = strip_host_prefix(thread_id);
    let raw_id = bare.strip_prefix("thread:card:")?;
    if raw_id.is_empty() {
        return None;
    }
    if let Some((host, _)) = canban_types::split_qualified_host_id(thread_id) {
        let qualified = canban_types::qualify_host_id(host, raw_id);
        if snapshot
            .cards
            .iter()
            .any(|c| c.id == qualified && snapshot.card_host(&c.id) == host)
        {
            return Some(qualified);
        }
        if snapshot
            .cards
            .iter()
            .any(|c| c.id == raw_id && snapshot.card_host(&c.id) == host)
        {
            return Some(raw_id.to_owned());
        }
        return Some(qualified);
    }
    Some(raw_id.to_owned())
}

pub fn card_for_thread<'a>(
    snapshot: &'a Snapshot,
    thread_id: &str,
) -> Option<&'a canban_types::Card> {
    let card_id = card_id_for_thread(snapshot, thread_id)?;
    snapshot
        .cards
        .iter()
        .find(|c| c.id == card_id && c.removed_at.is_none())
}

pub fn thread_scope_project_id(snapshot: &Snapshot, thread_id: &str) -> Option<String> {
    snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .and_then(|t| match &t.owner {
            ThreadOwner::Resource(r) => r.scope_id.clone(),
            ThreadOwner::Bot { .. } => t.scope_id.clone(),
        })
        .filter(|id| !id.trim().is_empty() && !is_global_project(id))
        .or_else(|| {
            card_for_thread(snapshot, thread_id)
                .map(|c| c.project_id.clone())
                .filter(|id| !id.trim().is_empty() && !is_global_project(id))
        })
        .or_else(|| {
            bot_for_thread(snapshot, thread_id)
                .filter(|b| b.scope == BotScope::Project)
                .and_then(|b| b.scope_id)
                .filter(|id| !id.trim().is_empty() && !is_global_project(id))
        })
}

pub fn format_json_compact(value: &Value) -> String {
    if value.is_null() {
        return String::new();
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}
