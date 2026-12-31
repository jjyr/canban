//! Multi-host entity ownership index and target-host routing.
//!
//! Privately owns both the live `entity_hosts` routing table (rebuilt from merged host snapshots)
//! and `acknowledged_owners` (entities freshly created/acknowledged on a host before the next
//! snapshot refresh catches up), ensuring cross-host ID collision qualification and consistent
//! routing across local and remote hosts.

use crate::slot::RemoteHostSlot;
use canban_types::Snapshot;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Mutex, RwLock},
};

/// Synchronized entity-to-host ownership table with collision-safe ID qualification and
/// multi-source RPC target resolution.
pub(crate) struct EntityOwnershipIndex {
    entity_hosts: RwLock<BTreeMap<String, String>>,
    acknowledged_owners: Mutex<BTreeMap<String, String>>,
}

impl EntityOwnershipIndex {
    pub(crate) fn new(initial_entity_hosts: BTreeMap<String, String>) -> Self {
        Self {
            entity_hosts: RwLock::new(initial_entity_hosts),
            acknowledged_owners: Mutex::new(BTreeMap::new()),
        }
    }

    /// Replaces the tracked entities owned by `host_id` with `snap_entities` while preserving
    /// any freshly acknowledged entities that have not yet appeared in a host snapshot.
    pub(crate) fn replace_host_owners(
        &self,
        host_id: &str,
        snap_entities: &BTreeMap<String, String>,
    ) {
        let acknowledged = self.acknowledged_owners.lock().unwrap();
        let mut eh = self.entity_hosts.write().unwrap();
        eh.retain(|k, v| {
            v != host_id
                || snap_entities.contains_key(k)
                || acknowledged.get(k).map(String::as_str) == Some(host_id)
        });
        for (k, v) in snap_entities {
            match eh.get(k) {
                Some(existing) if existing != v => {
                    eh.insert(canban_types::qualify_host_id(host_id, k), v.clone());
                }
                _ => {
                    eh.insert(k.clone(), v.clone());
                }
            }
        }
    }

    /// Records an acknowledged entity directly on `host_id` without re-qualifying (used for local
    /// creations and offline queued synthetic IDs).
    pub(crate) fn record_acknowledged(&self, entity_id: String, host_id: &str) {
        self.acknowledged_owners
            .lock()
            .unwrap()
            .insert(entity_id.clone(), host_id.to_owned());
        self.entity_hosts
            .write()
            .unwrap()
            .insert(entity_id, host_id.to_owned());
    }

    /// Claims ownership of `raw_id` for `host_id`, qualifying the ID when another host already
    /// owns `raw_id`. Returns `(tracked_id, was_qualified)`.
    pub(crate) fn claim_entity_id(&self, host_id: &str, raw_id: &str) -> (String, bool) {
        let existing_other = {
            let eh = self.entity_hosts.read().unwrap();
            eh.get(raw_id).is_some_and(|owner| owner != host_id)
        };
        let (tracked_id, qualified) = if existing_other {
            (canban_types::qualify_host_id(host_id, raw_id), true)
        } else {
            (raw_id.to_owned(), false)
        };
        self.record_acknowledged(tracked_id.clone(), host_id);
        (tracked_id, qualified)
    }

    /// Removes `raw_id` (and its host-qualified alias) from `acknowledged_owners` after deletion.
    pub(crate) fn forget_acknowledged(&self, host_id: &str, raw_id: &str) {
        let qualified = canban_types::qualify_host_id(host_id, raw_id);
        let mut owners = self.acknowledged_owners.lock().unwrap();
        owners.remove(raw_id);
        owners.remove(&qualified);
    }

    /// Qualifies conflicting entity IDs inside a remote RPC response using the live routing table.
    pub(crate) fn qualify_remote_response(&self, host_id: &str, val: &mut Value) {
        let eh = self.entity_hosts.read().unwrap();
        canban_types::qualify_remote_value_ids(val, host_id, &eh);
    }

    /// Reconciles `acknowledged_owners` into `merged.client.entity_hosts` and refreshes the live table.
    pub(crate) fn sync_from_merged_snapshot(&self, merged: &mut Snapshot) {
        self.acknowledged_owners.lock().unwrap().retain(|id, host| {
            if merged.client.entity_hosts.contains_key(id)
                || !merged.client.host_summaries.contains_key(host)
            {
                return false;
            }
            merged.client.entity_hosts.insert(id.clone(), host.clone());
            true
        });
        *self.entity_hosts.write().unwrap() = merged.client.entity_hosts.clone();
    }

    /// Returns a point-in-time clone of the live `entity_hosts` map for runtime-state merging.
    pub(crate) fn snapshot_owners(&self) -> BTreeMap<String, String> {
        self.entity_hosts.read().unwrap().clone()
    }

    /// Merges newly discovered terminal host mappings while preserving acknowledged owners.
    pub(crate) fn merge_terminal_owners(&self, terminal_hosts: &BTreeMap<String, String>) {
        let acknowledged: Vec<(String, String)> = self
            .acknowledged_owners
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut routing = self.entity_hosts.write().unwrap();
        for (tid, host) in terminal_hosts {
            routing.insert(tid.clone(), host.clone());
        }
        for (id, host) in acknowledged {
            routing.entry(id).or_insert(host);
        }
    }

    /// Resolves which host (`"local"` or a saved remote host ID) owns the target entity/project.
    pub(crate) fn resolve_target_host(
        &self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
        has_local_host: bool,
        handles_utility_locally: bool,
        hosts: &RwLock<BTreeMap<String, RemoteHostSlot>>,
    ) -> String {
        if let Some(explicit) = params["host_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return explicit.to_owned();
        }
        if handles_utility_locally {
            return "local".into();
        }
        if has_local_host {
            if method == "env.save" {
                return match params["scope"].as_str().unwrap_or("") {
                    "global" => "local".into(),
                    "project" => {
                        let target_id = params["target_id"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(tid) = target_id
                            && let Some((h, _)) = canban_types::split_qualified_host_id(tid)
                        {
                            return h.to_owned();
                        }
                        if let Some(pid) = active_project_id.filter(|s| !s.is_empty())
                            && let Some((h, _)) = canban_types::split_qualified_host_id(pid)
                            && target_id.is_none()
                        {
                            return h.to_owned();
                        }
                        let map = self.entity_hosts.read().unwrap();
                        target_id
                            .and_then(|id| map.get(id).cloned())
                            .or_else(|| {
                                active_project_id
                                    .filter(|s| !s.is_empty())
                                    .and_then(|pid| map.get(pid).cloned())
                            })
                            .unwrap_or_else(|| "local".into())
                    }
                    _ => "local".into(),
                };
            }
            if method == "snippet.create"
                && params["scope"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("global")
                    == "global"
            {
                return "local".into();
            }
            if method == "snippet.list" && params["scope"].as_str().map(str::trim) == Some("global")
            {
                return "local".into();
            }
            if canban_types::RpcPolicy::for_method(method).local_only {
                return "local".into();
            }
        }

        if (method.starts_with("chat.")
            || method.starts_with("agent.run")
            || method.starts_with("swarm.")
            || matches!(method, "workflow.trigger" | "workflow.queue.cancel"))
            && let Some(tid) = params["thread_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            if let Some((h, _)) = canban_types::split_qualified_host_id(tid) {
                return h.to_owned();
            }
            let card_id_from_thread = tid.strip_prefix("thread:card:").filter(|s| !s.is_empty());
            if let Some(cid) = card_id_from_thread
                && let Some((h, _)) = canban_types::split_qualified_host_id(cid)
            {
                return h.to_owned();
            }
            {
                let map = self.entity_hosts.read().unwrap();
                if let Some(h) = map.get(tid) {
                    return h.clone();
                }
                if let Some(cid) = card_id_from_thread
                    && let Some(h) = map.get(cid)
                {
                    return h.clone();
                }
            }
            {
                let ack = self.acknowledged_owners.lock().unwrap();
                if let Some(h) = ack.get(tid) {
                    return h.clone();
                }
                if let Some(cid) = card_id_from_thread
                    && let Some(h) = ack.get(cid)
                {
                    return h.clone();
                }
            }
            if has_local_host && tid == canban_types::MAIN_THREAD_ID {
                return "local".into();
            }
            let raw_tid = canban_types::unqualified_entity_id(tid);
            let raw_card_id = card_id_from_thread.map(canban_types::unqualified_entity_id);
            let guard = hosts.read().unwrap();
            for slot in guard.values() {
                let in_outbox = slot
                    .sync
                    .has_thread_or_card_in_outbox(tid, raw_tid, raw_card_id);
                let snap = slot.cache.snapshot();
                let in_threads = snap
                    .chat_threads
                    .iter()
                    .any(|t| t.id == tid || canban_types::unqualified_entity_id(&t.id) == raw_tid);
                let in_cards = raw_card_id.is_some_and(|cid| {
                    snap.cards
                        .iter()
                        .any(|c| c.id == cid || canban_types::unqualified_entity_id(&c.id) == cid)
                });
                if in_outbox || in_threads || in_cards {
                    return slot.saved.id.clone();
                }
            }
        }

        let candidates = entity_id_candidates(method, params);
        for candidate in &candidates {
            if let Some((h, _)) = canban_types::split_qualified_host_id(candidate) {
                return h.to_owned();
            }
        }
        {
            let map = self.entity_hosts.read().unwrap();
            for candidate in &candidates {
                if let Some(h) = map.get(*candidate) {
                    return h.clone();
                }
            }
        }
        let guard = hosts.read().unwrap();
        for candidate in candidates {
            if has_local_host
                && (candidate == canban_types::MAIN_THREAD_ID
                    || candidate == canban_types::MAIN_BOT_ID)
            {
                continue;
            }
            for slot in guard.values() {
                let in_outbox = slot.sync.has_entity_in_outbox(candidate);
                if in_outbox
                    || snapshot_contains_entity(slot.cache.snapshot(), candidate, has_local_host)
                {
                    return slot.saved.id.clone();
                }
            }
        }
        if let Some(pid) = active_project_id.filter(|s| !s.is_empty()) {
            if let Some((h, _)) = canban_types::split_qualified_host_id(pid) {
                return h.to_owned();
            }
            if let Some(h) = self.entity_hosts.read().unwrap().get(pid) {
                return h.clone();
            }
            for slot in guard.values() {
                let snap = slot.cache.snapshot();
                if snap.projects.iter().any(|p| p.id == pid)
                    || snapshot_contains_entity(snap, pid, has_local_host)
                {
                    return slot.saved.id.clone();
                }
            }
        }
        if has_local_host {
            return "local".into();
        }
        guard
            .values()
            .find(|s| s.saved.enabled && s.conn.has_client())
            .or_else(|| guard.values().find(|s| s.saved.enabled))
            .or_else(|| guard.values().next())
            .map(|s| s.saved.id.clone())
            .unwrap_or_default()
    }
}

pub(crate) fn normalize_card_thread_id_param(params: &mut Value, host_id: &str) {
    if let Some(tid) = params
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        && let Some(card_part) = tid.strip_prefix("thread:card:")
        && let Some((h, raw_card_id)) = canban_types::split_qualified_host_id(card_part)
        && h == host_id
        && let Some(obj) = params.as_object_mut()
    {
        obj.insert(
            "thread_id".into(),
            json!(format!("thread:card:{raw_card_id}")),
        );
    }
}

fn entity_id_candidates<'a>(method: &str, params: &'a Value) -> Vec<&'a str> {
    let keys: &[&str] = match method {
        m if m.starts_with("terminal.") => &[
            "terminal_id",
            "inherit_terminal_id",
            "card_id",
            "project_id",
            "worktree_id",
        ],
        m if m.starts_with("card.") || m.starts_with("timeline.") || m.starts_with("comment.") => {
            &["card_id", "project_id", "comment_id", "id"]
        }
        m if m.starts_with("project.") => &["project_id", "id"],
        m if m.starts_with("workflow.") => &[
            "thread_id",
            "run_id",
            "source_id",
            "workflow_id",
            "revision_id",
            "project_id",
            "card_id",
        ],
        m if m.starts_with("schedule.") => &["schedule_id", "schedule_run_id", "project_id"],
        m if m.starts_with("configuration.") => &["session_id", "project_id"],
        m if m.starts_with("merge_batch.") => &["batch_id", "project_id"],
        m if m.starts_with("bot.") => &[
            "bot_id",
            "thread_id",
            "schedule_id",
            "scope_id",
            "project_id",
            "id",
        ],
        m if m.starts_with("chat.") => &[
            "thread_id",
            "scope_id",
            "project_id",
            "bot_id",
            "card_id",
            "id",
        ],
        m if m.starts_with("action.") => &["action_id", "thread_id", "bot_id", "scope_id", "id"],
        m if m.starts_with("agent.run") => &["thread_id", "swarm_id", "run_id", "id"],
        m if m.starts_with("swarm.") => &["thread_id", "swarm_id", "id"],
        m if m.starts_with("channel.") => &[
            "account_id",
            "binding_id",
            "pairing_id",
            "bot_id",
            "default_bot_id",
            "id",
        ],
        m if m.starts_with("snippet.") => &["snippet_id", "id", "project_id"],
        m if m.starts_with("autopilot.") => &["project_id"],
        _ => &[
            "card_id",
            "project_id",
            "bot_id",
            "thread_id",
            "action_id",
            "acp_session_id",
            "schedule_id",
            "schedule_run_id",
            "run_id",
            "source_id",
            "workflow_id",
            "revision_id",
            "terminal_id",
            "worktree_id",
            "inherit_terminal_id",
            "session_id",
            "batch_id",
            "execution_id",
            "comment_id",
            "notification_id",
            "target_id",
            "id",
        ],
    };
    let mut out = Vec::new();
    for k in keys {
        if let Some(val) = params
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(val);
            if *k == "thread_id" {
                let raw = canban_types::unqualified_entity_id(val);
                if let Some(card_id) = raw.strip_prefix("thread:card:")
                    && !card_id.is_empty()
                {
                    out.push(card_id);
                }
            }
        }
    }
    out
}

fn snapshot_contains_entity(snap: &Snapshot, id: &str, exclude_global_snippets: bool) -> bool {
    let is_excluded_global_snippet = exclude_global_snippets
        && snap
            .prompt_snippets
            .iter()
            .any(|s| s.id == id && s.scope == canban_types::PromptSnippetScope::Global);
    if is_excluded_global_snippet {
        return false;
    }
    snap.client.entity_hosts.contains_key(id)
        || snap.projects.iter().any(|p| p.id == id)
        || snap.cards.iter().any(|c| c.id == id)
        || snap.terminals.iter().any(|t| t.id == id)
        || snap.workflow_runs.iter().any(|r| r.id == id)
        || snap.workflow_sources.iter().any(|s| s.id == id)
        || snap.schedule_states.iter().any(|s| s.id == id)
        || snap.configuration_sessions.iter().any(|s| s.id == id)
        || snap.merge_batches.iter().any(|b| b.id == id)
        || snap.bots.iter().any(|b| b.id == id)
        || snap.bot_schedules.iter().any(|s| s.id == id)
        || snap.chat_threads.iter().any(|t| t.id == id)
        || snap.pending_actions.iter().any(|a| a.id == id)
        || snap.acp_sessions.iter().any(|s| s.id == id)
        || snap.channel_accounts.iter().any(|a| a.id == id)
        || snap.channel_bindings.iter().any(|b| b.id == id)
        || snap.channel_pairings.iter().any(|p| p.id == id)
        || snap.prompt_snippets.iter().any(|s| s.id == id)
}
