//! Deterministic, bounded client-side chat history cache and incremental sync planner.

use crate::{
    AgentRunStatus, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus, SwarmStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Schema version for persisted [`ChatHistoryCache`] JSON blobs.
pub const CHAT_CACHE_VERSION: u32 = 1;
/// Maximum number of chat threads retained in the LRU cache.
pub const MAX_CACHED_THREADS: usize = 24;
/// Maximum number of messages retained per cached thread on disk / default window.
pub const MAX_MESSAGES_PER_THREAD: usize = 200;
/// Safety ceiling for in-memory messages when a user has explicitly loaded earlier history.
pub const MAX_EXPANDED_MESSAGES_PER_THREAD: usize = 4_000;
/// Maximum serialized JSON byte budget for persisted chat cache storage.
pub const MAX_CACHE_BYTES: usize = 1_500_000;

fn default_chat_cache_version() -> u32 {
    CHAT_CACHE_VERSION
}

/// Sync action chosen by [`ChatHistoryCache::plan_sync`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatSyncPlan {
    /// Cached messages are already synchronized with the server; no RPC needed.
    UpToDate,
    /// Fetch only messages with `sequence > after_sequence`.
    Incremental { after_sequence: u64, limit: usize },
    /// Fetch a full recent page from the server.
    FullPage { limit: usize },
}

/// Outcome of merging an incremental page via [`ChatHistoryCache::merge_incremental_page`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatCacheMergeOutcome {
    /// Incremental messages merged cleanly without sequence gaps.
    Merged { added: usize, updated: usize },
    /// Sequence discontinuity or missing cache entry requires a full page fetch.
    GapDetected,
}

/// Cached message history for a single chat thread.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatThreadCacheEntry {
    pub thread_id: String,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub max_sequence: u64,
    #[serde(default)]
    pub last_accessed_ms: u64,
    #[serde(skip)]
    pub history_expanded: bool,
}

fn entry_message_cap(entry: &ChatThreadCacheEntry) -> usize {
    if entry.history_expanded {
        MAX_EXPANDED_MESSAGES_PER_THREAD
    } else {
        MAX_MESSAGES_PER_THREAD
    }
}

/// Deterministic, bounded LRU cache of chat thread histories for incremental sync.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ChatHistoryCache {
    #[serde(default = "default_chat_cache_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub threads: BTreeMap<String, ChatThreadCacheEntry>,
}

impl Default for ChatHistoryCache {
    fn default() -> Self {
        Self::new(None)
    }
}

fn normalize_messages(messages: &mut Vec<ChatMessage>, max_messages: usize) {
    // Deduplicate by message `id`, keeping the latest copy in iteration order.
    let mut by_id: BTreeMap<String, ChatMessage> = BTreeMap::new();
    for msg in messages.drain(..) {
        by_id.insert(msg.id.clone(), msg);
    }
    *messages = by_id.into_values().collect();
    messages.sort_by(|a, b| a.sequence.cmp(&b.sequence).then_with(|| a.id.cmp(&b.id)));
    if messages.len() > max_messages {
        let drop_count = messages.len() - max_messages;
        messages.drain(0..drop_count);
    }
}

fn message_has_open_action_card(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|part| {
        matches!(
            part,
            ChatContentPart::ActionCard(card) if card.status == "open"
        )
    })
}

fn message_has_active_orchestration(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|part| match part {
        ChatContentPart::Subagent { status, .. } => {
            !AgentRunStatus::from_str_lossy(status).is_terminal()
        }
        ChatContentPart::SwarmAnchor { status, .. } => {
            SwarmStatus::from_str_lossy(status).is_active()
        }
        _ => false,
    })
}

impl ChatHistoryCache {
    /// Creates an empty cache scoped to `session_id`.
    pub fn new(session_id: Option<String>) -> Self {
        Self {
            version: CHAT_CACHE_VERSION,
            session_id,
            threads: BTreeMap::new(),
        }
    }

    /// Restores a cache from JSON, discarding corrupt payloads, unknown versions,
    /// or caches belonging to a different session.
    pub fn from_json_lossy(raw: &str, expected_session_id: Option<&str>) -> Self {
        let Ok(mut parsed) = serde_json::from_str::<Self>(raw) else {
            return Self::new(expected_session_id.map(str::to_owned));
        };
        if parsed.version != CHAT_CACHE_VERSION
            || parsed.session_id.as_deref() != expected_session_id
        {
            return Self::new(expected_session_id.map(str::to_owned));
        }
        for (tid, entry) in &mut parsed.threads {
            if entry.thread_id.is_empty() {
                entry.thread_id = tid.clone();
            }
            normalize_messages(&mut entry.messages, MAX_MESSAGES_PER_THREAD);
            entry.max_sequence = entry
                .messages
                .iter()
                .map(|m| m.sequence)
                .max()
                .unwrap_or(entry.max_sequence);
        }
        parsed.evict_lru_threads(MAX_CACHED_THREADS);
        parsed
    }

    /// Serializes the cache to JSON while enforcing [`MAX_CACHED_THREADS`],
    /// [`MAX_MESSAGES_PER_THREAD`] per serialized thread, and [`MAX_CACHE_BYTES`] via
    /// deterministic LRU eviction — without truncating in-memory expanded thread histories.
    pub fn to_json_bounded(&mut self) -> String {
        self.evict_lru_threads(MAX_CACHED_THREADS);
        let mut persist_view = Self {
            version: self.version,
            session_id: self.session_id.clone(),
            threads: self
                .threads
                .iter()
                .map(|(tid, entry)| {
                    let mut bounded = entry.clone();
                    normalize_messages(&mut bounded.messages, MAX_MESSAGES_PER_THREAD);
                    (tid.clone(), bounded)
                })
                .collect(),
        };
        let mut serialized =
            serde_json::to_string(&persist_view).unwrap_or_else(|_| "{}".to_owned());
        while serialized.len() > MAX_CACHE_BYTES && !persist_view.threads.is_empty() {
            if !persist_view.evict_one_lru_thread() {
                break;
            }
            serialized = serde_json::to_string(&persist_view).unwrap_or_else(|_| "{}".to_owned());
        }
        serialized
    }

    /// Returns a cloned snapshot of cached messages for `thread_id`.
    pub fn messages(&self, thread_id: &str) -> Vec<ChatMessage> {
        self.threads
            .get(thread_id)
            .map(|entry| entry.messages.clone())
            .unwrap_or_default()
    }

    /// Determines the minimal sync strategy required to reconcile `thread_id`
    /// with the server's `server_last_seq`.
    pub fn plan_sync(
        &self,
        thread_id: &str,
        server_last_seq: u64,
        open_actions_changed: bool,
        force_full: bool,
    ) -> ChatSyncPlan {
        if force_full {
            return ChatSyncPlan::FullPage {
                limit: MAX_MESSAGES_PER_THREAD,
            };
        }
        let Some(entry) = self.threads.get(thread_id) else {
            return ChatSyncPlan::FullPage {
                limit: MAX_MESSAGES_PER_THREAD,
            };
        };
        if entry.messages.is_empty() || server_last_seq < entry.max_sequence {
            return ChatSyncPlan::FullPage {
                limit: MAX_MESSAGES_PER_THREAD,
            };
        }

        let earliest_mutable_seq = entry
            .messages
            .iter()
            .filter(|msg| {
                msg.status == ChatMessageStatus::Streaming
                    || message_has_active_orchestration(msg)
                    || (open_actions_changed && message_has_open_action_card(msg))
            })
            .map(|msg| msg.sequence)
            .min();

        if let Some(seq) = earliest_mutable_seq {
            let after_sequence = seq.saturating_sub(1);
            if server_last_seq.saturating_sub(after_sequence) > MAX_MESSAGES_PER_THREAD as u64 {
                return ChatSyncPlan::FullPage {
                    limit: MAX_MESSAGES_PER_THREAD,
                };
            }
            return ChatSyncPlan::Incremental {
                after_sequence,
                limit: MAX_MESSAGES_PER_THREAD,
            };
        }

        if server_last_seq > entry.max_sequence {
            if server_last_seq.saturating_sub(entry.max_sequence) > MAX_MESSAGES_PER_THREAD as u64 {
                return ChatSyncPlan::FullPage {
                    limit: MAX_MESSAGES_PER_THREAD,
                };
            }
            return ChatSyncPlan::Incremental {
                after_sequence: entry.max_sequence,
                limit: MAX_MESSAGES_PER_THREAD,
            };
        }

        if open_actions_changed {
            return ChatSyncPlan::Incremental {
                after_sequence: entry.max_sequence.saturating_sub(20),
                limit: MAX_MESSAGES_PER_THREAD,
            };
        }

        ChatSyncPlan::UpToDate
    }

    /// Replaces `thread_id`'s cached messages with a full recent page.
    pub fn store_full_page(
        &mut self,
        thread_id: &str,
        mut messages: Vec<ChatMessage>,
        now_ms: u64,
    ) {
        normalize_messages(&mut messages, MAX_MESSAGES_PER_THREAD);
        let max_sequence = messages.iter().map(|m| m.sequence).max().unwrap_or(0);
        self.threads.insert(
            thread_id.to_owned(),
            ChatThreadCacheEntry {
                thread_id: thread_id.to_owned(),
                messages,
                max_sequence,
                last_accessed_ms: now_ms,
                history_expanded: false,
            },
        );
        self.evict_lru_threads(MAX_CACHED_THREADS);
    }

    /// Merges an incremental page fetched with `after_sequence` into the cached thread.
    pub fn merge_incremental_page(
        &mut self,
        thread_id: &str,
        after_sequence: u64,
        mut fetched: Vec<ChatMessage>,
        now_ms: u64,
    ) -> ChatCacheMergeOutcome {
        let Some(entry) = self.threads.get_mut(thread_id) else {
            return ChatCacheMergeOutcome::GapDetected;
        };
        fetched.sort_by(|a, b| a.sequence.cmp(&b.sequence).then_with(|| a.id.cmp(&b.id)));
        if let Some(first) = fetched.first()
            && first.sequence > after_sequence.saturating_add(1)
            && first.sequence > entry.max_sequence.saturating_add(1)
        {
            return ChatCacheMergeOutcome::GapDetected;
        }

        let mut added = 0usize;
        let mut updated = 0usize;
        for msg in fetched {
            if let Some(existing) = entry.messages.iter_mut().find(|m| m.id == msg.id) {
                *existing = msg;
                updated += 1;
            } else {
                entry.messages.push(msg);
                added += 1;
            }
        }
        let cap = entry_message_cap(entry);
        normalize_messages(&mut entry.messages, cap);
        entry.max_sequence = entry
            .messages
            .iter()
            .map(|m| m.sequence)
            .max()
            .unwrap_or(entry.max_sequence);
        entry.last_accessed_ms = now_ms;
        ChatCacheMergeOutcome::Merged { added, updated }
    }

    /// Merges an earlier (older) page of messages into the cached thread.
    pub fn prepend_earlier_page(
        &mut self,
        thread_id: &str,
        fetched: Vec<ChatMessage>,
        now_ms: u64,
    ) {
        if !self.threads.contains_key(thread_id) {
            self.store_full_page(thread_id, fetched, now_ms);
            return;
        }
        if let Some(entry) = self.threads.get_mut(thread_id) {
            entry.history_expanded = true;
            for msg in fetched {
                if let Some(existing) = entry.messages.iter_mut().find(|m| m.id == msg.id) {
                    *existing = msg;
                } else {
                    entry.messages.push(msg);
                }
            }
            normalize_messages(&mut entry.messages, MAX_EXPANDED_MESSAGES_PER_THREAD);
            entry.max_sequence = entry
                .messages
                .iter()
                .map(|m| m.sequence)
                .max()
                .unwrap_or(entry.max_sequence);
            entry.last_accessed_ms = now_ms;
        }
        self.evict_lru_threads(MAX_CACHED_THREADS);
    }

    /// Applies an incremental `chat.delta` patch to a cached thread entry if present.
    ///
    /// Rejects `FullMessage` patches whose sequence jumps past `entry.max_sequence + 1` so
    /// missed intermediate messages are never silently hidden behind an advanced `max_sequence`.
    pub fn apply_delta_patch(
        &mut self,
        thread_id: &str,
        patch: &ChatDeltaPatch,
        now_ms: u64,
    ) -> bool {
        let Some(entry) = self.threads.get_mut(thread_id) else {
            return false;
        };
        if let ChatDeltaPatch::FullMessage { message } = patch
            && message.sequence > entry.max_sequence.saturating_add(1)
        {
            return false;
        }
        if !patch.apply_to(&mut entry.messages) {
            return false;
        }
        let cap = entry_message_cap(entry);
        normalize_messages(&mut entry.messages, cap);
        entry.max_sequence = entry
            .messages
            .iter()
            .map(|m| m.sequence)
            .max()
            .unwrap_or(entry.max_sequence);
        entry.last_accessed_ms = now_ms;
        true
    }

    /// Prunes cached threads that are no longer present in `valid_ids`.
    pub fn retain_threads(&mut self, valid_ids: &BTreeSet<String>) {
        self.threads.retain(|id, _| valid_ids.contains(id));
    }

    fn evict_lru_threads(&mut self, max_threads: usize) {
        while self.threads.len() > max_threads {
            if !self.evict_one_lru_thread() {
                break;
            }
        }
    }

    fn evict_one_lru_thread(&mut self) -> bool {
        let victim = self
            .threads
            .iter()
            .min_by(|(id_a, a), (id_b, b)| {
                a.last_accessed_ms
                    .cmp(&b.last_accessed_ms)
                    .then_with(|| id_a.cmp(id_b))
            })
            .map(|(id, _)| id.clone());
        if let Some(id) = victim {
            self.threads.remove(&id);
            true
        } else {
            false
        }
    }
}

/// Pure scroll-follow state transition: remains pinned to the bottom whenever
/// `dist_from_bottom <= threshold`.
pub fn next_chat_follow_state(
    _current_follow: bool,
    dist_from_bottom: f32,
    threshold: f32,
) -> bool {
    dist_from_bottom <= threshold
}
