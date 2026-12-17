//! Bounded per-host LRU read cache stored on disk under `<host-cache>/reads/`.
use anyhow::Result;
use canban_types::{ChatDeltaPatch, ChatMessage, ChatMessageStatus, ChatThread};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub const DEFAULT_READ_CACHE_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_CACHED_CHAT_MESSAGES_PER_THREAD: usize = 200;
const MAX_IN_MEMORY_ENTRIES: usize = 64;
const STREAMING_DELTA_FLUSH_INTERVAL_MS: u64 = 500;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadCacheEntry {
    pub key: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub bytes: u64,
    pub last_accessed_ms: u64,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ReadCacheIndex {
    #[serde(default)]
    next_seq: u64,
    #[serde(default)]
    entries: BTreeMap<String, ReadCacheEntry>,
}

#[derive(Debug)]
pub struct ReadCache {
    dir: PathBuf,
    budget_bytes: u64,
    durability: canban_context::FsDurability,
    index: ReadCacheIndex,
    mem: BTreeMap<String, Value>,
    last_disk_flush_ms: BTreeMap<String, u64>,
    dirty_keys: BTreeSet<String>,
}

impl Drop for ReadCache {
    fn drop(&mut self) {
        let _ = self.flush_dirty();
    }
}

fn canonicalize_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let sorted: serde_json::Map<String, Value> = map
                .iter()
                .map(|(k, val)| (k.clone(), canonicalize_value(val)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect();
            Value::Object(sorted)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

/// Compute a stable hex digest for `(method, params)` ignoring routing/idempotency metadata.
///
/// For latest-page `chat.messages.list` requests (without `before_sequence`), normalizes the key
/// to `("chat.messages.list", { "thread_id": <unqualified_thread_id> })` so incremental
/// `after_sequence` and varying `limit` calls share a single canonical per-thread entry.
pub fn canonical_key(method: &str, params: &Value) -> String {
    if method == "chat.messages.list"
        && params.get("before_sequence").is_none_or(Value::is_null)
        && let Some(tid) = params
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let raw_tid = canban_types::unqualified_entity_id(tid);
        let payload = json!([method, { "thread_id": raw_tid }]);
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        return canban_context::digest(&bytes);
    }
    let mut clean = params.clone();
    if let Some(obj) = clean.as_object_mut() {
        obj.remove("host_id");
        obj.remove("request_key");
    }
    let payload = json!([method, canonicalize_value(&clean)]);
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    canban_context::digest(&bytes)
}

fn chat_messages_key(thread_id: &str) -> String {
    canonical_key("chat.messages.list", &json!({ "thread_id": thread_id }))
}

fn cap_chat_messages(messages: &mut Vec<ChatMessage>) {
    messages.sort_by_key(|m| (m.sequence, m.created_at));
    if messages.len() <= MAX_CACHED_CHAT_MESSAGES_PER_THREAD {
        return;
    }
    let mut excess = messages.len() - MAX_CACHED_CHAT_MESSAGES_PER_THREAD;
    messages.retain(|m| {
        if excess > 0 && !m.id.starts_with("optimistic:") {
            excess -= 1;
            false
        } else {
            true
        }
    });
    if messages.len() > MAX_CACHED_CHAT_MESSAGES_PER_THREAD {
        let drop_n = messages.len() - MAX_CACHED_CHAT_MESSAGES_PER_THREAD;
        messages.drain(0..drop_n);
    }
}

fn merge_chat_message(messages: &mut Vec<ChatMessage>, incoming: ChatMessage) {
    if !incoming.id.starts_with("optimistic:")
        && let Some(key) = incoming.client_request_key.as_deref()
    {
        messages.retain(|m| {
            !(m.id.starts_with("optimistic:") && m.client_request_key.as_deref() == Some(key))
        });
    } else if incoming.id.starts_with("optimistic:")
        && let Some(key) = incoming.client_request_key.as_deref()
        && messages.iter().any(|m| {
            !m.id.starts_with("optimistic:") && m.client_request_key.as_deref() == Some(key)
        })
    {
        return;
    }
    if let Some(existing) = messages.iter_mut().find(|m| m.id == incoming.id) {
        *existing = incoming;
    } else {
        messages.push(incoming);
    }
}

fn sync_thread_metadata_from_messages(page: &mut Value, messages: &[ChatMessage]) {
    let max_seq = messages
        .iter()
        .filter(|m| !m.id.starts_with("optimistic:"))
        .map(|m| m.sequence)
        .max();
    let max_ts = messages.iter().map(|m| m.created_at).max();
    if let Some(thread_obj) = page.get_mut("thread").and_then(Value::as_object_mut) {
        if let Some(seq) = max_seq {
            let cur = thread_obj
                .get("last_sequence")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if seq > cur {
                thread_obj.insert("last_sequence".into(), json!(seq));
            }
        }
        if let Some(ts) = max_ts {
            let cur = thread_obj
                .get("last_message_at")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if ts > cur {
                thread_obj.insert("last_message_at".into(), json!(ts));
            }
        }
    }
}

#[derive(Default)]
struct PersistMeta<'a> {
    card_id: Option<&'a str>,
    card_revision: Option<u64>,
    thread_id: Option<&'a str>,
}

impl ReadCache {
    pub fn open(dir: PathBuf, budget_bytes: u64) -> Self {
        Self::open_with_durability(dir, budget_bytes, canban_context::FsDurability::Full)
    }

    pub fn open_with_durability(
        dir: PathBuf,
        budget_bytes: u64,
        durability: canban_context::FsDurability,
    ) -> Self {
        let index_path = dir.join("index.json");
        let index = std::fs::read(&index_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<ReadCacheIndex>(&b).ok())
            .unwrap_or_default();
        Self {
            dir,
            budget_bytes,
            durability,
            index,
            mem: BTreeMap::new(),
            last_disk_flush_ms: BTreeMap::new(),
            dirty_keys: BTreeSet::new(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index.json")
    }

    fn entry_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    fn save_index(&self) -> Result<()> {
        canban_context::atomic_with_durability(
            &self.index_path(),
            &serde_json::to_vec(&self.index)?,
            self.durability,
        )
    }

    pub fn total_bytes(&self) -> u64 {
        self.index.entries.values().map(|e| e.bytes).sum()
    }

    pub fn len(&self) -> usize {
        self.index.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.entries.is_empty()
    }

    fn insert_mem(&mut self, key: String, val: Value) {
        self.mem.insert(key.clone(), val);
        while self.mem.len() > MAX_IN_MEMORY_ENTRIES {
            let evict_key = self
                .mem
                .keys()
                .filter(|k| **k != key && !self.dirty_keys.contains(*k))
                .min_by_key(|k| {
                    self.index
                        .entries
                        .get(*k)
                        .map(|e| (e.last_accessed_ms, e.seq))
                        .unwrap_or((0, 0))
                })
                .cloned();
            let Some(k) = evict_key else {
                break;
            };
            self.mem.remove(&k);
        }
    }

    fn load_entry_value(&mut self, key: &str) -> Option<Value> {
        if let Some(val) = self.mem.get(key) {
            return Some(val.clone());
        }
        if !self.index.entries.contains_key(key) {
            return None;
        }
        let path = self.entry_path(key);
        let data = std::fs::read(&path).ok()?;
        let val: Value = serde_json::from_slice(&data).ok()?;
        self.insert_mem(key.to_owned(), val.clone());
        Some(val)
    }

    fn persist_entry(
        &mut self,
        key: String,
        method: &str,
        response: &Value,
        meta: PersistMeta<'_>,
        now_ms: u64,
    ) -> Result<()> {
        let bytes_vec = serde_json::to_vec(response)?;
        let size = bytes_vec.len() as u64;
        if size > self.budget_bytes {
            return Ok(());
        }
        canban_context::atomic_with_durability(
            &self.entry_path(&key),
            &bytes_vec,
            self.durability,
        )?;
        self.index.next_seq = self.index.next_seq.saturating_add(1);
        let seq = self.index.next_seq;
        let normalized_thread_id = meta
            .thread_id
            .map(canban_types::unqualified_entity_id)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.index.entries.insert(
            key.clone(),
            ReadCacheEntry {
                key: key.clone(),
                method: method.to_owned(),
                card_id: meta.card_id.map(str::to_owned),
                card_revision: meta.card_revision,
                thread_id: normalized_thread_id,
                bytes: size,
                last_accessed_ms: now_ms,
                seq,
            },
        );
        self.dirty_keys.remove(&key);
        self.last_disk_flush_ms.insert(key.clone(), now_ms);
        self.insert_mem(key, response.clone());
        self.evict_over_budget();
        self.save_index()
    }

    pub fn flush_dirty(&mut self) -> Result<()> {
        if self.dirty_keys.is_empty() {
            return Ok(());
        }
        let keys: Vec<String> = std::mem::take(&mut self.dirty_keys).into_iter().collect();
        let mut any_written = false;
        for key in keys {
            let Some(val) = self.mem.get(&key).cloned() else {
                continue;
            };
            let Ok(bytes_vec) = serde_json::to_vec(&val) else {
                continue;
            };
            let size = bytes_vec.len() as u64;
            if size > self.budget_bytes {
                continue;
            }
            if canban_context::atomic_with_durability(
                &self.entry_path(&key),
                &bytes_vec,
                self.durability,
            )
            .is_ok()
            {
                if let Some(entry) = self.index.entries.get_mut(&key) {
                    entry.bytes = size;
                    self.last_disk_flush_ms
                        .insert(key.clone(), entry.last_accessed_ms);
                }
                any_written = true;
            }
        }
        if any_written {
            self.evict_over_budget();
            self.save_index()?;
        }
        Ok(())
    }

    pub fn put(
        &mut self,
        method: &str,
        params: &Value,
        response: &Value,
        card_id: Option<&str>,
        card_revision: Option<u64>,
        now_ms: u64,
    ) -> Result<()> {
        let key = canonical_key(method, params);
        let thread_id = if method == "chat.messages.list" {
            params.get("thread_id").and_then(Value::as_str)
        } else {
            None
        };
        self.persist_entry(
            key,
            method,
            response,
            PersistMeta {
                card_id,
                card_revision,
                thread_id,
            },
            now_ms,
        )
    }

    pub fn get(&mut self, method: &str, params: &Value, now_ms: u64) -> Option<Value> {
        let key = canonical_key(method, params);
        let val = self.load_entry_value(&key)?;
        self.index.next_seq = self.index.next_seq.saturating_add(1);
        let seq = self.index.next_seq;
        if let Some(entry) = self.index.entries.get_mut(&key) {
            entry.last_accessed_ms = now_ms;
            entry.seq = seq;
            let _ = self.save_index();
        }
        Some(val)
    }

    /// Lock-light cache lookup that reads from memory (or disk on cold start) without fsyncing
    /// `index.json`, suitable for 0ms synchronous cache-first UI hydration.
    pub fn get_cached(&mut self, method: &str, params: &Value, now_ms: u64) -> Option<Value> {
        let key = canonical_key(method, params);
        let val = self.load_entry_value(&key)?;
        self.index.next_seq = self.index.next_seq.saturating_add(1);
        let seq = self.index.next_seq;
        if let Some(entry) = self.index.entries.get_mut(&key) {
            entry.last_accessed_ms = now_ms;
            entry.seq = seq;
        }
        Some(val)
    }

    /// Stores a `chat.messages.list` response, merging incremental `after_sequence` deltas into
    /// the cached canonical message page instead of overwriting prior history.
    pub fn put_chat_messages_page(
        &mut self,
        thread_id: &str,
        params: &Value,
        response: &Value,
        now_ms: u64,
    ) -> Result<()> {
        if params.get("before_sequence").is_some_and(|v| !v.is_null()) {
            return self.put("chat.messages.list", params, response, None, None, now_ms);
        }
        let key = chat_messages_key(thread_id);
        let is_incremental = params
            .get("after_sequence")
            .and_then(Value::as_u64)
            .is_some();
        let incoming: Vec<ChatMessage> = response
            .get("messages")
            .and_then(|v| serde_json::from_value::<Vec<ChatMessage>>(v.clone()).ok())
            .unwrap_or_default();

        let merged_page = if is_incremental {
            let Some(mut existing) = self.load_entry_value(&key) else {
                // Never persist an incomplete tail-only incremental page on a cold/evicted cache miss.
                return Ok(());
            };
            let mut messages: Vec<ChatMessage> = existing
                .get("messages")
                .and_then(|v| serde_json::from_value::<Vec<ChatMessage>>(v.clone()).ok())
                .unwrap_or_default();
            for msg in incoming {
                merge_chat_message(&mut messages, msg);
            }
            cap_chat_messages(&mut messages);
            if let Some(thread_val) = response.get("thread")
                && !thread_val.is_null()
            {
                existing["thread"] = thread_val.clone();
            }
            if let Some(rc_val) = response.get("read_cursor")
                && !rc_val.is_null()
            {
                existing["read_cursor"] = rc_val.clone();
            }
            existing["messages"] = serde_json::to_value(&messages)?;
            sync_thread_metadata_from_messages(&mut existing, &messages);
            existing
        } else {
            let mut page = response.clone();
            let mut messages = incoming;
            cap_chat_messages(&mut messages);
            page["messages"] = serde_json::to_value(&messages)?;
            sync_thread_metadata_from_messages(&mut page, &messages);
            page
        };

        self.persist_entry(
            key,
            "chat.messages.list",
            &merged_page,
            PersistMeta {
                thread_id: Some(thread_id),
                ..Default::default()
            },
            now_ms,
        )
    }

    /// Initializes an empty cached page for a newly created thread if not already present.
    pub fn init_chat_thread_if_absent(&mut self, thread: &ChatThread, now_ms: u64) -> Result<()> {
        let key = chat_messages_key(&thread.id);
        if self.index.entries.contains_key(&key) {
            return Ok(());
        }
        let page = json!({
            "thread": thread,
            "messages": [],
            "read_cursor": Value::Null,
        });
        self.persist_entry(
            key,
            "chat.messages.list",
            &page,
            PersistMeta {
                thread_id: Some(&thread.id),
                ..Default::default()
            },
            now_ms,
        )
    }

    /// Appends or updates a message in the cached `chat.messages.list` entry for `thread_id`,
    /// only when that thread is already cached.
    pub fn upsert_chat_message_if_cached(
        &mut self,
        thread_id: &str,
        msg: &ChatMessage,
        now_ms: u64,
    ) -> Result<bool> {
        let key = chat_messages_key(thread_id);
        let Some(mut page) = self.load_entry_value(&key) else {
            return Ok(false);
        };
        let mut messages: Vec<ChatMessage> = page
            .get("messages")
            .and_then(|v| serde_json::from_value::<Vec<ChatMessage>>(v.clone()).ok())
            .unwrap_or_default();
        merge_chat_message(&mut messages, msg.clone());
        cap_chat_messages(&mut messages);
        page["messages"] = serde_json::to_value(&messages)?;
        sync_thread_metadata_from_messages(&mut page, &messages);
        self.persist_entry(
            key,
            "chat.messages.list",
            &page,
            PersistMeta {
                thread_id: Some(thread_id),
                ..Default::default()
            },
            now_ms,
        )?;
        Ok(true)
    }

    /// Applies an incoming `PushFrame::ChatDelta` patch/message to the cached `chat.messages.list`
    /// entry for `thread_id` when present. Updates in-memory state immediately and persists to
    /// disk on full/final/structural updates or when the streaming flush interval elapses.
    pub fn apply_chat_delta_if_cached(
        &mut self,
        thread_id: &str,
        patch: Option<&Value>,
        message: Option<&Value>,
        now_ms: u64,
    ) -> Result<bool> {
        let key = chat_messages_key(thread_id);
        if !self.index.entries.contains_key(&key) {
            return Ok(false);
        }
        let Some(mut page) = self.load_entry_value(&key) else {
            return Ok(false);
        };
        let mut messages: Vec<ChatMessage> = page
            .get("messages")
            .and_then(|v| serde_json::from_value::<Vec<ChatMessage>>(v.clone()).ok())
            .unwrap_or_default();

        let mut applied = false;
        let mut flush_now = false;

        if let Some(patch_val) = patch
            && let Ok(delta_patch) = serde_json::from_value::<ChatDeltaPatch>(patch_val.clone())
        {
            match delta_patch {
                ChatDeltaPatch::FullMessage { message: full_msg } => {
                    flush_now = true;
                    merge_chat_message(&mut messages, full_msg);
                    applied = true;
                }
                other => {
                    let is_upsert = matches!(other, ChatDeltaPatch::UpsertPart { .. });
                    if other.apply_to(&mut messages) {
                        applied = true;
                        if is_upsert {
                            flush_now = true;
                        }
                    }
                }
            }
        }

        if !applied
            && let Some(msg_val) = message
            && let Ok(full_msg) = serde_json::from_value::<ChatMessage>(msg_val.clone())
        {
            flush_now = full_msg.status != ChatMessageStatus::Streaming;
            merge_chat_message(&mut messages, full_msg);
            applied = true;
        }

        if !applied {
            return Ok(false);
        }

        cap_chat_messages(&mut messages);
        page["messages"] = serde_json::to_value(&messages)?;
        sync_thread_metadata_from_messages(&mut page, &messages);

        let last_flush = self.last_disk_flush_ms.get(&key).copied().unwrap_or(0);
        let interval_elapsed =
            now_ms.saturating_sub(last_flush) >= STREAMING_DELTA_FLUSH_INTERVAL_MS;
        if flush_now || interval_elapsed {
            self.persist_entry(
                key,
                "chat.messages.list",
                &page,
                PersistMeta {
                    thread_id: Some(thread_id),
                    ..Default::default()
                },
                now_ms,
            )?;
        } else {
            self.index.next_seq = self.index.next_seq.saturating_add(1);
            let seq = self.index.next_seq;
            if let Some(entry) = self.index.entries.get_mut(&key) {
                entry.last_accessed_ms = now_ms;
                entry.seq = seq;
            }
            self.dirty_keys.insert(key.clone());
            self.insert_mem(key, page);
        }
        Ok(true)
    }

    /// Removes all cached `chat.messages.list` entries (canonical and `before_sequence` pages)
    /// belonging to `thread_id`.
    pub fn remove_chat_thread(&mut self, thread_id: &str) -> Result<()> {
        let raw_tid = canban_types::unqualified_entity_id(thread_id).trim();
        let canonical = chat_messages_key(raw_tid);
        let mut keys_to_remove: BTreeSet<String> = BTreeSet::new();
        keys_to_remove.insert(canonical);
        let mut legacy_candidates: Vec<String> = Vec::new();
        for (k, entry) in &self.index.entries {
            if entry.method != "chat.messages.list" {
                continue;
            }
            if entry.thread_id.as_deref() == Some(raw_tid) {
                keys_to_remove.insert(k.clone());
            } else if entry.thread_id.is_none() {
                legacy_candidates.push(k.clone());
            }
        }
        for k in legacy_candidates {
            if let Some(val) = self.load_entry_value(&k) {
                let matches_thread = val
                    .get("thread")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .is_some_and(|id| canban_types::unqualified_entity_id(id) == raw_tid)
                    || val
                        .get("messages")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|m| m.get("thread_id"))
                        .and_then(Value::as_str)
                        .is_some_and(|id| canban_types::unqualified_entity_id(id) == raw_tid);
                if matches_thread {
                    keys_to_remove.insert(k);
                }
            }
        }
        let mut removed_any = false;
        for key in keys_to_remove {
            self.mem.remove(&key);
            self.dirty_keys.remove(&key);
            self.last_disk_flush_ms.remove(&key);
            if self.index.entries.remove(&key).is_some() {
                let _ = std::fs::remove_file(self.entry_path(&key));
                removed_any = true;
            }
        }
        if removed_any {
            self.save_index()?;
        }
        Ok(())
    }

    pub fn has_fresh_timeline(&self, card_id: &str, card_revision: u64) -> bool {
        let key = canonical_key(
            "timeline.list",
            &serde_json::json!({"card_id": card_id, "tail": true, "limit": 200, "view": "full"}),
        );
        self.index.entries.get(&key).is_some_and(|e| {
            e.card_revision == Some(card_revision) && self.entry_path(&key).exists()
        })
    }

    pub fn remove_all(&mut self) {
        self.index.entries.clear();
        self.mem.clear();
        self.dirty_keys.clear();
        self.last_disk_flush_ms.clear();
        if self.dir.exists() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn evict_over_budget(&mut self) {
        while self.total_bytes() > self.budget_bytes {
            let Some(oldest_key) = self
                .index
                .entries
                .values()
                .min_by_key(|e| (e.last_accessed_ms, e.seq))
                .map(|e| e.key.clone())
            else {
                break;
            };
            self.index.entries.remove(&oldest_key);
            self.mem.remove(&oldest_key);
            self.dirty_keys.remove(&oldest_key);
            self.last_disk_flush_ms.remove(&oldest_key);
            let _ = std::fs::remove_file(self.entry_path(&oldest_key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_key_ignores_host_id_and_request_key() {
        let a = canonical_key(
            "timeline.list",
            &json!({"card_id": "c1", "tail": true, "host_id": "h1", "request_key": "r1"}),
        );
        let b = canonical_key(
            "timeline.list",
            &json!({"tail": true, "card_id": "c1", "request_key": "r2"}),
        );
        assert_eq!(a, b);
    }

    #[test]
    fn lru_eviction_enforces_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let entry_val = json!({"payload": "x".repeat(40)});
        let single_bytes = serde_json::to_vec(&entry_val).unwrap().len() as u64;
        let mut cache = ReadCache::open(dir.path().join("reads"), single_bytes * 2);

        cache
            .put(
                "timeline.list",
                &json!({"card_id": "c1"}),
                &entry_val,
                Some("c1"),
                Some(1),
                10,
            )
            .unwrap();
        cache
            .put(
                "timeline.list",
                &json!({"card_id": "c2"}),
                &entry_val,
                Some("c2"),
                Some(1),
                20,
            )
            .unwrap();
        assert_eq!(cache.len(), 2);

        // Touch c1 so c2 becomes the least recently used.
        assert!(
            cache
                .get("timeline.list", &json!({"card_id": "c1"}), 30)
                .is_some()
        );

        cache
            .put(
                "timeline.list",
                &json!({"card_id": "c3"}),
                &entry_val,
                Some("c3"),
                Some(1),
                40,
            )
            .unwrap();

        assert_eq!(cache.len(), 2);
        assert!(cache.total_bytes() <= single_bytes * 2);
        assert!(
            cache
                .get("timeline.list", &json!({"card_id": "c2"}), 50)
                .is_none()
        );
        assert!(
            cache
                .get("timeline.list", &json!({"card_id": "c1"}), 50)
                .is_some()
        );
        assert!(
            cache
                .get("timeline.list", &json!({"card_id": "c3"}), 50)
                .is_some()
        );
    }
}
