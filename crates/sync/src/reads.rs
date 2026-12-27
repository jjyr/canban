//! Bounded per-host LRU read cache stored on disk under `<host-cache>/reads/`.
use anyhow::{Result, ensure};
use canban_types::{ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus, ChatThread};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

pub const DEFAULT_READ_CACHE_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_CACHED_CHAT_MESSAGES_PER_THREAD: usize = 200;
const READ_CACHE_SNAPSHOT_VERSION: u32 = 1;
const MAX_IN_MEMORY_ENTRIES: usize = 64;
const STREAMING_DELTA_FLUSH_INTERVAL_MS: u64 = 500;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReadCacheSnapshot {
    version: u32,
    #[serde(default)]
    next_seq: u64,
    #[serde(default)]
    entries_meta: BTreeMap<String, ReadCacheEntry>,
    #[serde(default)]
    payloads: BTreeMap<String, Value>,
}

#[derive(Debug)]
pub struct ReadCache {
    #[cfg(not(target_arch = "wasm32"))]
    dir: PathBuf,
    budget_bytes: u64,
    #[cfg(not(target_arch = "wasm32"))]
    durability: canban_context::FsDurability,
    in_memory: bool,
    index: ReadCacheIndex,
    mem: BTreeMap<String, Value>,
    last_disk_flush_ms: BTreeMap<String, u64>,
    dirty_keys: BTreeSet<String>,
}

impl Drop for ReadCache {
    fn drop(&mut self) {
        if !self.in_memory {
            let _ = self.flush_dirty();
        }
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
        return digest(&bytes);
    }
    let mut clean = params.clone();
    if let Some(obj) = clean.as_object_mut() {
        obj.remove("host_id");
        obj.remove("request_key");
    }
    let payload = json!([method, canonicalize_value(&clean)]);
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    digest(&bytes)
}

fn chat_messages_key(thread_id: &str) -> String {
    canonical_key("chat.messages.list", &json!({ "thread_id": thread_id }))
}

fn cap_chat_messages(messages: &mut Vec<ChatMessage>) -> bool {
    messages.sort_by_key(|m| (m.sequence, m.created_at));
    if messages.len() <= MAX_CACHED_CHAT_MESSAGES_PER_THREAD {
        return false;
    }
    let before_len = messages.len();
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
    crate::dst_assert!(
        messages.len() <= MAX_CACHED_CHAT_MESSAGES_PER_THREAD,
        "chat read-cache cap exceeded: {} > {MAX_CACHED_CHAT_MESSAGES_PER_THREAD}",
        messages.len()
    );
    messages.len() < before_len
}

fn is_optimistic_message(msg: &ChatMessage) -> bool {
    msg.id.starts_with("optimistic:") || !crate::is_valid_chat_sequence(msg.sequence)
}

fn is_terminal_chat_status(status: ChatMessageStatus) -> bool {
    !matches!(status, ChatMessageStatus::Streaming)
}

fn json_rough_len(val: &Value) -> usize {
    match val {
        Value::Null => 0,
        Value::Bool(_) => 4,
        Value::Number(_) => 8,
        Value::String(s) => s.len(),
        Value::Array(arr) => arr.iter().map(json_rough_len).sum::<usize>() + arr.len(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| k.len() + json_rough_len(v) + 1)
            .sum(),
    }
}

fn status_progress_rank(status: &str) -> usize {
    match status.trim().to_ascii_lowercase().as_str() {
        "" => 0,
        "queued" | "pending" | "open" | "waiting" | "starting" => 16,
        "running" | "in_progress" | "active" | "streaming" | "working" => 32,
        "done" | "completed" | "complete" | "ok" | "success" | "succeeded" | "resolved"
        | "approved" | "denied" | "failed" | "error" | "cancelled" | "canceled" | "interrupted"
        | "closed" | "skipped" | "timeout" => 64,
        _ => 24,
    }
}

fn part_progress_bytes(part: &ChatContentPart) -> usize {
    match part {
        ChatContentPart::Text { text } | ChatContentPart::Thinking { text } => text.len(),
        ChatContentPart::Image {
            name, data_base64, ..
        } => name.len() + data_base64.len(),
        ChatContentPart::Plan { steps } => steps
            .iter()
            .map(|s| s.label.len() + status_progress_rank(&s.status) + 1)
            .sum(),
        ChatContentPart::ToolCall {
            name,
            arguments,
            status,
            output,
            error,
            ..
        } => {
            name.len()
                + status_progress_rank(status)
                + json_rough_len(arguments)
                + output.as_ref().map_or(0, |o| 16 + json_rough_len(o))
                + error.as_ref().map_or(0, String::len)
        }
        ChatContentPart::Subagent {
            task,
            latest_activity,
            steps,
            summary,
            error,
            step_count,
            ..
        } => {
            task.len()
                + latest_activity.as_ref().map_or(0, String::len)
                + steps.len().saturating_mul(16)
                + summary.as_ref().map_or(0, String::len)
                + error.as_ref().map_or(0, String::len)
                + (*step_count as usize)
        }
        ChatContentPart::SwarmAnchor {
            title,
            status,
            roster,
            board_message_count,
            latest_board_preview,
            ..
        } => {
            title.len()
                + status_progress_rank(status)
                + roster.len().saturating_mul(16)
                + (*board_message_count as usize).saturating_mul(8)
                + latest_board_preview.as_ref().map_or(0, |b| b.text.len())
        }
        ChatContentPart::DiffSummary { summary, files, .. } => {
            summary.len() + files.len().saturating_mul(16)
        }
        ChatContentPart::RichEmbed(e) => {
            e.title.len()
                + e.subtitle.as_ref().map_or(0, String::len)
                + e.fields.len().saturating_mul(16)
        }
        ChatContentPart::ActionCard(a) => {
            a.title.len() + a.body.len() + status_progress_rank(&a.status)
        }
    }
}

fn message_content_bytes(msg: &ChatMessage) -> usize {
    msg.parts.iter().map(part_progress_bytes).sum()
}

/// Monotonically merges an incoming `ChatMessage` into an existing cached/UI `ChatMessage`:
/// - Real persisted server messages always supersede synthetic `optimistic:*` / `u64::MAX` placeholders.
/// - Terminal statuses (`Completed` / `Failed` / `Interrupted`) are never downgraded back to `Streaming`.
/// - Same-status `Streaming` messages never rewind to fewer parts, shorter streamed text/content,
///   or an older `updated_at` timestamp when an out-of-order `chat.messages.list` arrives after newer
///   `ChatDelta` chunks.
pub fn merge_chat_message_monotonic(existing: &ChatMessage, incoming: &ChatMessage) -> ChatMessage {
    let existing_opt = is_optimistic_message(existing);
    let incoming_opt = is_optimistic_message(incoming);
    if existing_opt && !incoming_opt {
        return incoming.clone();
    }
    if !existing_opt && incoming_opt {
        return existing.clone();
    }

    let existing_terminal = is_terminal_chat_status(existing.status);
    let incoming_terminal = is_terminal_chat_status(incoming.status);

    if existing_terminal && !incoming_terminal {
        return existing.clone();
    }
    if !existing_terminal && incoming_terminal {
        return incoming.clone();
    }

    if existing_terminal && incoming_terminal {
        if incoming.updated_at < existing.updated_at {
            return existing.clone();
        }
        if incoming.updated_at == existing.updated_at {
            let ex_bytes = message_content_bytes(existing);
            let in_bytes = message_content_bytes(incoming);
            if incoming.parts.len() < existing.parts.len()
                || (incoming.parts.len() == existing.parts.len() && in_bytes < ex_bytes)
            {
                return existing.clone();
            }
        }
        return incoming.clone();
    }

    // Both are `Streaming`: guard against stale `chat.messages.list` rewinding `ChatDelta` progress.
    // Note `ChatDeltaPatch::AppendText`/`AppendThinking` advance `parts` in place without bumping
    // `updated_at`, so content/parts progress takes precedence over `updated_at`.
    let ex_bytes = message_content_bytes(existing);
    let in_bytes = message_content_bytes(incoming);
    let any_stream_part_shorter = existing.parts.iter().zip(incoming.parts.iter()).any(
        |(ex_p, in_p)| match (ex_p, in_p) {
            (ChatContentPart::Text { text: a }, ChatContentPart::Text { text: b })
            | (ChatContentPart::Thinking { text: a }, ChatContentPart::Thinking { text: b }) => {
                b.len() < a.len()
            }
            _ => false,
        },
    );

    let keep_existing = incoming.parts.len() < existing.parts.len()
        || in_bytes < ex_bytes
        || any_stream_part_shorter
        || (incoming.parts.len() == existing.parts.len()
            && in_bytes == ex_bytes
            && incoming.updated_at < existing.updated_at);

    if keep_existing {
        let mut merged = existing.clone();
        merged.updated_at = existing.updated_at.max(incoming.updated_at);
        merged
    } else {
        let mut merged = incoming.clone();
        merged.updated_at = existing.updated_at.max(incoming.updated_at);
        merged
    }
}

/// Returns `true` when inserting `incoming` into `messages` would introduce a missing
/// sequence gap (e.g., cached `[1..=4]` receiving `seq=6` after missing `seq=5` during a
/// brief disconnect). Rejecting gapped inserts keeps `ReadCache` as a contiguous prefix so
/// incremental `after_sequence` refreshes backfill missing messages instead of skipping them.
fn chat_message_creates_sequence_gap(messages: &[ChatMessage], incoming: &ChatMessage) -> bool {
    if is_optimistic_message(incoming) || incoming.sequence == 0 {
        return false;
    }
    if messages.iter().any(|m| {
        m.id == incoming.id || (!is_optimistic_message(m) && m.sequence == incoming.sequence)
    }) {
        return false;
    }
    match messages
        .iter()
        .filter(|m| !is_optimistic_message(m) && m.sequence > 0)
        .map(|m| m.sequence)
        .max()
    {
        Some(max_seq) => incoming.sequence > max_seq.saturating_add(1),
        None => incoming.sequence > 1,
    }
}

fn merge_chat_message(messages: &mut Vec<ChatMessage>, incoming: ChatMessage) {
    let incoming_is_optimistic = is_optimistic_message(&incoming);
    if !incoming_is_optimistic && let Some(key) = incoming.client_request_key.as_deref() {
        messages.retain(|m| {
            !(is_optimistic_message(m) && m.client_request_key.as_deref() == Some(key))
        });
    } else if incoming_is_optimistic
        && let Some(key) = incoming.client_request_key.as_deref()
        && messages
            .iter()
            .any(|m| !is_optimistic_message(m) && m.client_request_key.as_deref() == Some(key))
    {
        return;
    }
    if let Some(existing) = messages.iter_mut().find(|m| m.id == incoming.id) {
        *existing = merge_chat_message_monotonic(existing, &incoming);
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
    /// Creates a portable bounded in-memory [`ReadCache`] without filesystem backing.
    pub fn new_in_memory(budget_bytes: u64) -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            dir: PathBuf::new(),
            budget_bytes,
            #[cfg(not(target_arch = "wasm32"))]
            durability: canban_context::FsDurability::NoSync,
            in_memory: true,
            index: ReadCacheIndex::default(),
            mem: BTreeMap::new(),
            last_disk_flush_ms: BTreeMap::new(),
            dirty_keys: BTreeSet::new(),
        }
    }

    /// Serializes the cache entries and payloads into a portable bounded JSON snapshot
    /// (`{ version, next_seq, entries_meta, payloads }`) bounded by `budget_bytes`.
    pub fn to_json_snapshot(&self) -> Result<Vec<u8>> {
        let mut entries_meta = BTreeMap::new();
        let mut payloads = BTreeMap::new();
        let mut total_bytes: u64 = 0;

        for (key, meta) in &self.index.entries {
            let val_opt = self
                .mem
                .get(key)
                .cloned()
                .or_else(|| self.read_disk_entry(key));
            let Some(val) = val_opt else {
                continue;
            };
            let size = serde_json::to_vec(&val)?.len() as u64;
            if size > self.budget_bytes {
                continue;
            }
            let mut normalized = meta.clone();
            normalized.key = key.clone();
            normalized.bytes = size;
            total_bytes = total_bytes.saturating_add(size);
            entries_meta.insert(key.clone(), normalized);
            payloads.insert(key.clone(), val);
        }

        while total_bytes > self.budget_bytes {
            let Some(oldest_key) = entries_meta
                .iter()
                .min_by_key(|(_, e)| (e.last_accessed_ms, e.seq))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = entries_meta.remove(&oldest_key) {
                total_bytes = total_bytes.saturating_sub(removed.bytes);
            }
            payloads.remove(&oldest_key);
        }

        let snap = ReadCacheSnapshot {
            version: READ_CACHE_SNAPSHOT_VERSION,
            next_seq: self.index.next_seq,
            entries_meta,
            payloads,
        };
        Ok(serde_json::to_vec(&snap)?)
    }

    /// Restores an in-memory [`ReadCache`] from a JSON snapshot produced by
    /// [`Self::to_json_snapshot`], enforcing `budget_bytes` LRU eviction and rejecting corrupt
    /// or unsupported-version blobs.
    pub fn from_json_snapshot(bytes: &[u8], budget_bytes: u64) -> Result<Self> {
        let mut snap: ReadCacheSnapshot = serde_json::from_slice(bytes)?;
        ensure!(
            snap.version == READ_CACHE_SNAPSHOT_VERSION,
            "Unsupported read cache snapshot version: {}",
            snap.version
        );
        let mut cache = Self::new_in_memory(budget_bytes);
        let mut max_seq = snap.next_seq;
        for (key, mut meta) in snap.entries_meta {
            let Some(val) = snap.payloads.remove(&key) else {
                continue;
            };
            let size = serde_json::to_vec(&val)?.len() as u64;
            if size > budget_bytes {
                continue;
            }
            meta.key = key.clone();
            meta.bytes = size;
            max_seq = max_seq.max(meta.seq);
            cache.index.entries.insert(key.clone(), meta);
            cache.mem.insert(key, val);
        }
        cache.index.next_seq = max_seq;
        cache.evict_over_budget();
        Ok(cache)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn open(dir: PathBuf, budget_bytes: u64) -> Self {
        Self::open_with_durability(dir, budget_bytes, canban_context::FsDurability::Full)
    }

    #[cfg(not(target_arch = "wasm32"))]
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
            in_memory: false,
            index,
            mem: BTreeMap::new(),
            last_disk_flush_ms: BTreeMap::new(),
            dirty_keys: BTreeSet::new(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn index_path(&self) -> PathBuf {
        self.dir.join("index.json")
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn entry_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    fn read_disk_entry(&self, key: &str) -> Option<Value> {
        #[cfg(not(target_arch = "wasm32"))]
        if !self.in_memory {
            let data = std::fs::read(self.entry_path(key)).ok()?;
            return serde_json::from_slice::<Value>(&data).ok();
        }
        let _ = key;
        None
    }

    fn write_disk_entry(&self, key: &str, bytes_vec: &[u8]) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        if !self.in_memory {
            return canban_context::atomic_with_durability(
                &self.entry_path(key),
                bytes_vec,
                self.durability,
            );
        }
        let _ = (key, bytes_vec);
        Ok(())
    }

    fn save_index(&self) -> Result<()> {
        if self.in_memory {
            return Ok(());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            canban_context::atomic_with_durability(
                &self.index_path(),
                &serde_json::to_vec(&self.index)?,
                self.durability,
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(())
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.index
            .entries
            .values()
            .fold(0u64, |acc, e| acc.saturating_add(e.bytes))
    }

    pub fn len(&self) -> usize {
        self.index.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.entries.is_empty()
    }

    /// Read-only leak probe: `(index_entries, resident_payloads, indexed_bytes, budget_bytes)`.
    pub fn leak_probe(&self) -> (usize, usize, u64, u64) {
        let bytes = self.index.entries.values().map(|e| e.bytes).sum();
        (
            self.index.entries.len(),
            self.mem.len(),
            bytes,
            self.budget_bytes,
        )
    }

    fn insert_mem(&mut self, key: String, val: Value) {
        self.mem.insert(key.clone(), val);
        if self.in_memory {
            return;
        }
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
        if self.in_memory || !self.index.entries.contains_key(key) {
            return None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let path = self.entry_path(key);
            let data = std::fs::read(&path).ok()?;
            let val: Value = serde_json::from_slice(&data).ok()?;
            self.insert_mem(key.to_owned(), val.clone());
            Some(val)
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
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
        if !self.in_memory {
            #[cfg(not(target_arch = "wasm32"))]
            canban_context::atomic_with_durability(
                &self.entry_path(&key),
                &bytes_vec,
                self.durability,
            )?;
        }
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
                if self.in_memory {
                    self.index.entries.remove(&key);
                    self.mem.remove(&key);
                    self.last_disk_flush_ms.remove(&key);
                }
                continue;
            }
            if self.write_disk_entry(&key, &bytes_vec).is_ok() {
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
            if cap_chat_messages(&mut messages) {
                existing["has_more_before"] = json!(true);
            }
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
            let mut messages = if let Some(existing_page) = self.load_entry_value(&key) {
                let existing_msgs: Vec<ChatMessage> = existing_page
                    .get("messages")
                    .and_then(|v| serde_json::from_value::<Vec<ChatMessage>>(v.clone()).ok())
                    .unwrap_or_default();
                let max_incoming_seq = incoming
                    .iter()
                    .filter(|m| !is_optimistic_message(m))
                    .map(|m| m.sequence)
                    .max()
                    .unwrap_or(0);
                // Seed from existing messages that overlap `incoming` (for monotonic merge) plus
                // any strictly newer real messages that arrived via `ChatDelta` / `chat.send`
                // while this slow full-page `chat.messages.list` was in flight.
                let incoming_ids: BTreeSet<&str> = incoming.iter().map(|m| m.id.as_str()).collect();
                let mut merged: Vec<ChatMessage> = existing_msgs
                    .into_iter()
                    .filter(|m| {
                        incoming_ids.contains(m.id.as_str())
                            || (!is_optimistic_message(m) && m.sequence > max_incoming_seq)
                    })
                    .collect();
                for msg in incoming {
                    merge_chat_message(&mut merged, msg);
                }
                merged
            } else {
                incoming
            };
            if cap_chat_messages(&mut messages) {
                page["has_more_before"] = json!(true);
            }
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
        if chat_message_creates_sequence_gap(&messages, msg) {
            return Ok(false);
        }
        merge_chat_message(&mut messages, msg.clone());
        if cap_chat_messages(&mut messages) {
            page["has_more_before"] = json!(true);
        }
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
                    if !chat_message_creates_sequence_gap(&messages, &full_msg) {
                        flush_now = true;
                        merge_chat_message(&mut messages, full_msg);
                        applied = true;
                    }
                }
                ChatDeltaPatch::SessionTokenUsage { session_usage } => {
                    page["session_usage"] = match session_usage {
                        Some(su) => serde_json::to_value(su)?,
                        None => serde_json::Value::Null,
                    };
                    applied = true;
                }
                other => {
                    let target_is_terminal = messages
                        .iter()
                        .find(|m| m.id == other.message_id())
                        .is_some_and(|m| is_terminal_chat_status(m.status));
                    if !target_is_terminal {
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
        }

        if !applied
            && let Some(msg_val) = message
            && let Ok(full_msg) = serde_json::from_value::<ChatMessage>(msg_val.clone())
            && !chat_message_creates_sequence_gap(&messages, &full_msg)
        {
            flush_now = full_msg.status != ChatMessageStatus::Streaming;
            merge_chat_message(&mut messages, full_msg);
            applied = true;
        }

        if !applied {
            return Ok(false);
        }

        if cap_chat_messages(&mut messages) {
            page["has_more_before"] = json!(true);
        }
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

    /// Applies an incoming `PushFrame::ChatDelta` patch/message to an already in-memory cached
    /// `chat.messages.list` entry with **zero disk I/O**, marking the entry dirty for deferred
    /// flush. Returns `(applied, wants_disk_flush)`.
    pub fn apply_chat_delta_in_memory_if_cached(
        &mut self,
        thread_id: &str,
        patch: Option<&Value>,
        message: Option<&Value>,
        now_ms: u64,
    ) -> Result<(bool, bool)> {
        let key = chat_messages_key(thread_id);
        let Some(mut page) = self.mem.get(&key).cloned() else {
            return Ok((false, false));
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
                    if !chat_message_creates_sequence_gap(&messages, &full_msg) {
                        flush_now = true;
                        merge_chat_message(&mut messages, full_msg);
                        applied = true;
                    }
                }
                ChatDeltaPatch::SessionTokenUsage { session_usage } => {
                    page["session_usage"] = match session_usage {
                        Some(su) => serde_json::to_value(su)?,
                        None => serde_json::Value::Null,
                    };
                    applied = true;
                }
                other => {
                    let target_is_terminal = messages
                        .iter()
                        .find(|m| m.id == other.message_id())
                        .is_some_and(|m| is_terminal_chat_status(m.status));
                    if !target_is_terminal {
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
        }

        if !applied
            && let Some(msg_val) = message
            && let Ok(full_msg) = serde_json::from_value::<ChatMessage>(msg_val.clone())
            && !chat_message_creates_sequence_gap(&messages, &full_msg)
        {
            flush_now = full_msg.status != ChatMessageStatus::Streaming;
            merge_chat_message(&mut messages, full_msg);
            applied = true;
        }

        if !applied {
            return Ok((false, false));
        }

        if cap_chat_messages(&mut messages) {
            page["has_more_before"] = json!(true);
        }
        page["messages"] = serde_json::to_value(&messages)?;
        sync_thread_metadata_from_messages(&mut page, &messages);

        let last_flush = self.last_disk_flush_ms.get(&key).copied().unwrap_or(0);
        let interval_elapsed =
            now_ms.saturating_sub(last_flush) >= STREAMING_DELTA_FLUSH_INTERVAL_MS;
        self.index.next_seq = self.index.next_seq.saturating_add(1);
        let seq = self.index.next_seq;
        if let Some(entry) = self.index.entries.get_mut(&key) {
            entry.last_accessed_ms = now_ms;
            entry.seq = seq;
        }
        self.dirty_keys.insert(key.clone());
        self.insert_mem(key, page);
        Ok((true, !self.in_memory && (flush_now || interval_elapsed)))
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
                if !self.in_memory {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let _ = std::fs::remove_file(self.entry_path(&key));
                    }
                }
                removed_any = true;
            }
        }
        if removed_any {
            self.save_index()?;
        }
        Ok(())
    }

    /// Evicts cached `chat.messages.list` entries that contain non-terminal inline orchestration
    /// projections (`SwarmAnchor` or `Subagent` in active/running/queued states). Called on host
    /// reconnect/resync so server-side crash recovery or off-stream swarm completion/cancellation
    /// never leaves stale `"active"` anchors stranded in `ReadCache`.
    pub fn invalidate_active_orchestration_chat_threads(&mut self) -> Result<usize> {
        fn is_terminal_orch_status(status: &str) -> bool {
            matches!(
                status.trim().to_ascii_lowercase().as_str(),
                "completed" | "failed" | "cancelled" | "interrupted" | "stopped"
            )
        }

        let candidates: Vec<String> = self
            .index
            .entries
            .iter()
            .filter(|(_, e)| e.method == "chat.messages.list")
            .map(|(k, _)| k.clone())
            .collect();

        let mut keys_to_remove: Vec<String> = Vec::new();
        for key in candidates {
            let Some(val) = self.load_entry_value(&key) else {
                continue;
            };
            let Some(msgs) = val
                .get("messages")
                .and_then(|v| serde_json::from_value::<Vec<ChatMessage>>(v.clone()).ok())
            else {
                continue;
            };
            let has_active_orch = msgs.iter().any(|m| {
                m.parts.iter().any(|p| match p {
                    ChatContentPart::SwarmAnchor { status, .. }
                    | ChatContentPart::Subagent { status, .. } => !is_terminal_orch_status(status),
                    _ => false,
                })
            });
            if has_active_orch {
                keys_to_remove.push(key);
            }
        }

        let removed = keys_to_remove.len();
        if removed == 0 {
            return Ok(0);
        }
        for key in keys_to_remove {
            self.mem.remove(&key);
            self.dirty_keys.remove(&key);
            self.last_disk_flush_ms.remove(&key);
            if self.index.entries.remove(&key).is_some() && !self.in_memory {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let _ = std::fs::remove_file(self.entry_path(&key));
                }
            }
        }
        self.save_index()?;
        Ok(removed)
    }

    pub fn clear(&mut self) {
        self.remove_all();
    }

    pub fn remove_all(&mut self) {
        self.index.entries.clear();
        self.mem.clear();
        self.dirty_keys.clear();
        self.last_disk_flush_ms.clear();
        if !self.in_memory {
            #[cfg(not(target_arch = "wasm32"))]
            if self.dir.exists() {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
    }

    fn evict_over_budget(&mut self) {
        while self.total_bytes() > self.budget_bytes {
            let Some(oldest_key) = self
                .index
                .entries
                .iter()
                .min_by_key(|(_, e)| (e.last_accessed_ms, e.seq))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.index.entries.remove(&oldest_key);
            self.mem.remove(&oldest_key);
            self.dirty_keys.remove(&oldest_key);
            self.last_disk_flush_ms.remove(&oldest_key);
            if !self.in_memory {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let _ = std::fs::remove_file(self.entry_path(&oldest_key));
                }
            }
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
