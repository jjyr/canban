//! UI-agnostic Chat Turn & Message-Reconciliation Engine.
//!
//! This deep module owns the core state-machine invariants shared across Desktop, Native Mobile,
//! and WASM WebUI chat surfaces without platform conditionals:
//!
//! 1. **Monotonic Message Merge & Placeholder Ordering**:
//!    - Sequenced server messages (`sequence != u64::MAX`, non-placeholder) sort strictly by
//!      `sequence`.
//!    - Unsequenced pending placeholders (`optimistic:*`, `offline:*`, or `sequence == u64::MAX`)
//!      trail in chronological `created_at` order (preserving insertion order for same-millisecond
//!      sends), deduplicated by `id` or `client_request_key`, and atomically replaced when a
//!      confirmed server message carrying the matching `client_request_key` lands.
//!    - Terminal statuses (`Completed`, `Interrupted`, `Failed`) and longer streaming payloads are
//!      never regressed by stale full-page or incremental `chat.messages.list` responses.
//!
//! 2. **Streaming -> Settled Turn Reconciliation & Stuck-`"Writing…"` Guard**:
//!    - Every `chat.messages.list` response reconciles `threads[tid]`, `pending_turns[tid]`,
//!      `settled_turns[tid]`, `stopping_threads`, `queued_stop_threads`,
//!      `offline_queued_messages`, and `session_usage` in a single atomic transition.
//!    - `settled_turns[tid]` suppresses stale `snapshot.active_acp_state` up to
//!      `compute_settled_turn_sequence` (absorbing concurrent mid-turn `N+1` non-trigger messages
//!      without swallowing genuinely newer user/external/schedule turns) and guards against stuck
//!      `"Writing…"` when a fetched page already ends with a terminal assistant message while
//!      `snapshot` is still behind or active.
//!    - `pending_turns[tid]` clears on matching/strictly-newer non-placeholder assistant messages
//!      or when ACP is idle after the turn's user message has persisted, while staying armed
//!      across native-steer rotation/fallback until a post-steer assistant message appears or ACP
//!      settles non-active.
//!
//! 3. **Optimistic Send / Steer / Idempotency-Key / Offline-Queue / Auto-Drain Lifecycle**:
//!    - Content-fingerprinted `client_request_key` reuse prevents duplicate server messages on
//!      retries of an unchanged `(text, images)` payload and invalidates immediately when the
//!      draft changes.
//!    - [`dispatch_turn_rpc`] owns the entire send/steer lifecycle: resolving/minting idempotency
//!      keys, clearing stop/cancel/settlement latches, arming `optimistic:<key>` + `PendingTurnState`,
//!      dispatching `chat.send`/`chat.steer`, settling `offline_queued` / `optimistic_online` /
//!      committed ACKs (including native-steer arming), and rolling back on error.
//!    - FIFO auto-drain pops the next queued message only on a natural `streaming: true -> false`
//!      transition when no stop, pending turn, suppression latch, or cancel latch is active.
//!
//! 4. **Per-Thread Serialized Config Update Queue (`ThreadConfigQueue`)**:
//!    - Strict per-thread FIFO serialization for `chat.thread.update` (`acp_agent`, `acp_model`,
//!      `reasoning_effort`, `orchestrator`) paired with optimistic `InFlightGuard` overlays.
//!    - On failure, all queued follow-up mutations for that thread are cancelled and rolled back
//!      atomically alongside `presenter::refresh`.

use crate::presenter::{InFlightGuard, Ui, dispatch_complete_concurrent, is_true_offline_queued};
use crate::{InFlightMutationKind, InFlightMutations};
use canban_types::{
    AcpSessionState, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus,
    ChatSenderKind, SessionTokenUsage, Snapshot,
};
use nsh_core::prelude::{Signal, effect};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::state::{
    ChatImageAttachment, QueuedChatMessage, ThreadMessagesState, evict_chat_thread_cache_lru,
    notify_thread_messages_synced, thread_active_acp_state, thread_is_streaming, touch_thread_lru,
    trim_thread_messages,
};

/// Optimistic local state for a turn whose `chat.send`/`chat.steer` is in flight
/// or whose server receipt returned `assistant_message_id` (or `native_steer: true`)
/// before `chat.delta` arrived.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingTurnState {
    pub started_at_ms: u64,
    pub request_key: String,
    pub assistant_message_id: Option<String>,
    pub baseline_sequence: u64,
    pub is_native_steer: bool,
}

/// Terminal settlement marker recorded immediately on receiving a non-user terminal
/// `ChatDelta` (`Completed` / `Interrupted` / `Failed`) or a terminal `chat.messages.list`
/// reconciliation so UI streaming state flips `false` without waiting for stale
/// `snapshot.active_acp_state` to refresh.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettledTurnMarker {
    pub message_id: String,
    pub sequence: u64,
}

// ---------------------------------------------------------------------------
// 1. Per-Thread Serialized Config Update Queue
// ---------------------------------------------------------------------------

struct PendingThreadConfigRpc {
    thread_id: String,
    params: Value,
    guard: InFlightGuard,
    on_complete: Box<dyn FnOnce(Result<Value, String>) + 'static>,
}

#[derive(Default)]
struct ThreadConfigSlot {
    in_flight: bool,
    pending: VecDeque<PendingThreadConfigRpc>,
}

/// Per-thread FIFO queue ensuring at most one `chat.thread.update` config RPC is in flight
/// per thread across Desktop and Mobile surfaces.
#[derive(Default)]
pub(super) struct ThreadConfigQueue {
    slots: BTreeMap<String, ThreadConfigSlot>,
}

impl ThreadConfigQueue {
    fn enqueue(&mut self, item: PendingThreadConfigRpc) -> Option<PendingThreadConfigRpc> {
        let slot = self.slots.entry(item.thread_id.clone()).or_default();
        if slot.in_flight {
            slot.pending.push_back(item);
            None
        } else {
            slot.in_flight = true;
            Some(item)
        }
    }

    fn on_success(&mut self, thread_id: &str) -> Option<PendingThreadConfigRpc> {
        let slot = self.slots.get_mut(thread_id)?;
        if let Some(next_item) = slot.pending.pop_front() {
            Some(next_item)
        } else {
            self.slots.remove(thread_id);
            None
        }
    }

    fn on_failure(&mut self, thread_id: &str) -> Vec<PendingThreadConfigRpc> {
        self.slots
            .remove(thread_id)
            .map(|slot| slot.pending.into_iter().collect())
            .unwrap_or_default()
    }

    fn clear_thread(&mut self, thread_id: &str) {
        self.slots.remove(thread_id);
    }

    fn is_active(&self, thread_id: &str) -> bool {
        self.slots.get(thread_id).is_some_and(|s| s.in_flight)
    }
}

pub(crate) fn is_thread_config_update_in_flight(ui: Ui, thread_id: &str) -> bool {
    ui.chats
        .turn_sync
        .thread_config_queue
        .try_with(|q| q.is_active(thread_id))
        .unwrap_or(false)
}

/// Enqueues a per-thread `chat.thread.update` config mutation (`acp_agent`, `acp_model`,
/// `reasoning_effort`, `orchestrator`) with immediate optimistic projection (`InFlightGuard`)
/// and strict per-thread FIFO serialization so consecutive clicks never drop or reorder on WAN.
///
/// When no RPC dispatcher is attached (preview/offline gallery mode), applies the optimistic
/// overlay directly to `ui.snapshot`.
pub fn dispatch_thread_config_update(
    ui: Ui,
    thread_id: String,
    params: Value,
    in_flight_kind: InFlightMutationKind,
    on_complete: impl FnOnce(Result<Value, String>) + 'static,
) {
    if thread_id.is_empty() {
        return;
    }
    if !ui.has_rpc_dispatcher() {
        let mut local = InFlightMutations::default();
        local.begin(thread_id, in_flight_kind);
        ui.snapshot.update(|s| local.overlay(s));
        return;
    }
    let guard = ui.begin_in_flight_guard(thread_id.clone(), in_flight_kind);
    let item = PendingThreadConfigRpc {
        thread_id: thread_id.clone(),
        params,
        guard,
        on_complete: Box::new(on_complete),
    };
    let dispatch_now = ui
        .chats
        .turn_sync
        .thread_config_queue
        .try_with(|q| q.enqueue(item))
        .flatten();
    if let Some(first) = dispatch_now {
        run_thread_config_rpc(ui, first);
    }
}

fn run_thread_config_rpc(ui: Ui, item: PendingThreadConfigRpc) {
    let PendingThreadConfigRpc {
        thread_id,
        params,
        guard,
        on_complete,
    } = item;
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| {
        guard.finish(res.is_ok(), None);
        if res.is_err() {
            let dropped = ui
                .chats
                .turn_sync
                .thread_config_queue
                .try_with(|q| q.on_failure(&thread_id))
                .unwrap_or_default();
            for pending in dropped {
                pending.guard.finish(false, None);
            }
            crate::presenter::refresh(ui);
        } else {
            let next = ui
                .chats
                .turn_sync
                .thread_config_queue
                .try_with(|q| q.on_success(&thread_id))
                .flatten();
            if let Some(next_item) = next {
                run_thread_config_rpc(ui, next_item);
            }
        }
        on_complete(res);
    });
}

// ---------------------------------------------------------------------------
// 2. Pure Message Ordering, Monotonic Merge, Fingerprinting & Settlement Math
// ---------------------------------------------------------------------------

pub(crate) fn is_placeholder_message(msg: &ChatMessage) -> bool {
    msg.id.starts_with("optimistic:") || msg.id.starts_with("offline:") || msg.sequence == u64::MAX
}

pub(crate) fn placeholder_request_key(msg: &ChatMessage) -> Option<&str> {
    is_placeholder_message(msg)
        .then_some(msg.client_request_key.as_deref())
        .flatten()
        .filter(|k| !k.is_empty())
}

/// Highest message sequence that has settled (not a placeholder, valid server sequence, and not
/// still `Streaming`). Ensures thinking/offline placeholders never advance `last_read_sequence`
/// prematurely or leak `u64::MAX`.
pub(crate) fn settled_highwater_sequence(messages: &[ChatMessage]) -> u64 {
    messages
        .iter()
        .filter(|m| {
            !is_placeholder_message(m)
                && m.sequence <= i64::MAX as u64
                && m.status != ChatMessageStatus::Streaming
        })
        .map(|m| m.sequence)
        .max()
        .unwrap_or(0)
}

/// Computes the wire `after_sequence` cursor for an incremental `chat.messages.list` fetch
/// (`WHERE sequence > after_sequence ORDER BY sequence ASC`).
///
/// - When any non-placeholder message is still `Streaming`, rewinds to
///   `min_streaming.saturating_sub(1)` so in-place streaming updates on that message are
///   re-fetched cleanly.
/// - When the message at `highwater` is already terminal (`status != Streaming`) and no
///   earlier message is `Streaming`, returns `highwater` directly so a large completed
///   previous turn is not re-fetched into the byte budget.
pub(crate) fn incremental_fetch_cursor(
    messages: &[ChatMessage],
    highwater: u64,
    extra_min_streaming: Option<u64>,
) -> u64 {
    let min_streaming = messages
        .iter()
        .filter(|m| !is_placeholder_message(m) && m.status == ChatMessageStatus::Streaming)
        .map(|m| m.sequence)
        .min();
    let effective_streaming = match (min_streaming, extra_min_streaming) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(streaming_seq) = effective_streaming {
        return streaming_seq.min(highwater).saturating_sub(1);
    }
    let has_terminal_highwater = messages
        .iter()
        .any(|m| !is_placeholder_message(m) && m.sequence == highwater);
    if has_terminal_highwater {
        highwater
    } else {
        highwater.saturating_sub(1)
    }
}

/// Computes the wire `after_sequence` for an incremental `chat.messages.list` fetch using the
/// shared thread cache plus any caller-supplied streaming floor and sequence hint.
pub(crate) fn compute_incremental_after_seq(
    ui: Ui,
    thread_id: &str,
    extra_min_streaming: Option<u64>,
    known_seq_hint: Option<u64>,
    page_limit: u64,
) -> Option<u64> {
    ui.chats.threads.with_untracked(|map| {
        map.get(thread_id)
            .filter(|st| st.initialized && st.highwater_sequence > 0)
            .and_then(|st| {
                let wire_after = incremental_fetch_cursor(
                    &st.messages,
                    st.highwater_sequence,
                    extra_min_streaming,
                );
                let known_high = known_seq_hint
                    .filter(|&s| s != u64::MAX)
                    .map_or(st.highwater_sequence, |s| st.highwater_sequence.max(s));
                (known_high.saturating_sub(wire_after) < page_limit).then_some(wire_after)
            })
    })
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Deterministic payload fingerprint from trimmed text and image `(name, mime_type, data_base64)`
/// tuples so `client_request_key` is only reused on retries of the exact same message payload.
pub(crate) fn send_payload_fingerprint(text: &str, images: &[(&str, &str, &str)]) -> String {
    let trimmed = text.trim();
    let mut fp = format!("t:{}:{trimmed}", trimmed.len());
    for (name, mime, b64) in images {
        let h = fnv1a_64(b64.as_bytes());
        fp.push_str(&format!("\0i:{name}:{mime}:{}:{h:016x}", b64.len()));
    }
    fp
}

pub(crate) fn send_payload_fingerprint_attachments(
    text: &str,
    images: &[ChatImageAttachment],
) -> String {
    let refs: Vec<(&str, &str, &str)> = images
        .iter()
        .map(|i| {
            (
                i.name.as_str(),
                i.mime_type.as_str(),
                i.data_base64.as_str(),
            )
        })
        .collect();
    send_payload_fingerprint(text, &refs)
}

fn queue_items_request_key(items: &[QueuedChatMessage]) -> Option<String> {
    match items {
        [] => None,
        [single] => Some(single.id.clone()),
        many => Some(
            many.iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>()
                .join("+"),
        ),
    }
}

pub(crate) fn delta_matches_pending_turn(
    pending: &PendingTurnState,
    delta_patch: &ChatDeltaPatch,
    target_sequence: Option<u64>,
) -> bool {
    match delta_patch {
        ChatDeltaPatch::FullMessage { message } => {
            message.sender_kind != ChatSenderKind::User
                && (pending.assistant_message_id.as_deref() == Some(message.id.as_str())
                    || (message.sequence != u64::MAX
                        && message.sequence > pending.baseline_sequence))
        }
        other => {
            pending.assistant_message_id.as_deref() == Some(other.message_id())
                || target_sequence
                    .is_some_and(|seq| seq != u64::MAX && seq > pending.baseline_sequence)
        }
    }
}

/// Applies an incremental `ChatDeltaPatch` (`AppendText` / `AppendThinking` / `UpsertPart`)
/// only if the target message is still `Streaming` (matching `ReadCache`'s guard so late
/// buffered chunks never duplicate text on an already-terminal message).
pub(crate) fn apply_incremental_delta_to_messages(
    messages: &mut Vec<ChatMessage>,
    delta_patch: &ChatDeltaPatch,
) -> (bool, Option<u64>) {
    let target_id = delta_patch.message_id();
    if let Some(target) = messages.iter().find(|m| m.id == target_id) {
        let seq = Some(target.sequence);
        if target.status != ChatMessageStatus::Streaming {
            return (true, seq);
        }
        return (delta_patch.apply_to(messages), seq);
    }
    (false, None)
}

/// Stable sort for thread messages that keeps sequenced messages (`sequence != u64::MAX`)
/// ordered strictly by `sequence` and unsequenced pending placeholders (`sequence == u64::MAX`)
/// trailing in chronological `created_at` order (mapping zero timestamps to `u64::MAX` so
/// untimestamped synthetics never sort ahead of timestamped placeholders, and relying on Rust's
/// stable sort to preserve insertion order for same-millisecond sends).
pub(crate) fn sort_chat_messages_preserving_order(messages: &mut [ChatMessage]) {
    messages.sort_by_key(|m| {
        if m.sequence == u64::MAX {
            (
                u64::MAX,
                if m.created_at == 0 {
                    u64::MAX
                } else {
                    m.created_at
                },
            )
        } else {
            (m.sequence, 0)
        }
    });
}

fn upsert_message_monotonic(list: &mut Vec<ChatMessage>, msg: ChatMessage) {
    if let Some(slot) = list.iter_mut().find(|m| m.id == msg.id) {
        *slot = canban_sync::merge_chat_message_monotonic(slot, &msg);
    } else {
        list.push(msg);
    }
}

fn has_confirmed_real_by_key(list: &[ChatMessage], key: &str) -> bool {
    list.iter()
        .any(|m| !is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key))
}

fn merge_or_push_placeholder(list: &mut Vec<ChatMessage>, ph: ChatMessage) {
    let matched_real_by_id = list
        .iter()
        .any(|m| !is_placeholder_message(m) && m.id == ph.id);
    let matched_real_by_key = ph
        .client_request_key
        .as_deref()
        .is_some_and(|key| has_confirmed_real_by_key(list, key));
    if matched_real_by_id || matched_real_by_key {
        return;
    }
    let ph_key = placeholder_request_key(&ph);
    if let Some(existing) = list.iter_mut().find(|m| {
        m.id == ph.id
            || (ph_key.is_some()
                && is_placeholder_message(m)
                && m.client_request_key.as_deref() == ph_key)
    }) {
        *existing = canban_sync::merge_chat_message_monotonic(existing, &ph);
    } else {
        list.push(ph);
    }
}

/// Monotonically merge incoming `chat.messages.list` messages into `messages` (used by both
/// Desktop and Mobile/WebUI). Preserves terminal statuses, longer in-flight `ChatDelta` chunks,
/// newer real messages (`sequence > max_incoming_seq`), and unmatched optimistic/offline
/// placeholders deduplicated by `id` or `client_request_key` in original insertion order.
pub(crate) fn merge_chat_messages_monotonic(
    messages: &mut Vec<ChatMessage>,
    incoming: Vec<ChatMessage>,
    is_full_page: bool,
) {
    let prev = std::mem::take(messages);
    if !is_full_page {
        let mut merged = prev;
        for inc in incoming {
            let inc_is_placeholder = is_placeholder_message(&inc);
            if !inc_is_placeholder && let Some(key) = inc.client_request_key.as_deref() {
                merged.retain(|m| {
                    !(is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key))
                });
            } else if inc_is_placeholder
                && let Some(key) = inc.client_request_key.as_deref()
                && has_confirmed_real_by_key(&merged, key)
            {
                continue;
            }
            let inc_key = placeholder_request_key(&inc);
            if let Some(existing) = merged.iter_mut().find(|m| {
                m.id == inc.id
                    || (inc_key.is_some()
                        && is_placeholder_message(m)
                        && m.client_request_key.as_deref() == inc_key)
            }) {
                *existing = canban_sync::merge_chat_message_monotonic(existing, &inc);
            } else {
                merged.push(inc);
            }
        }
        sort_chat_messages_preserving_order(&mut merged);
        *messages = merged;
        return;
    }

    let max_incoming_seq = incoming
        .iter()
        .filter(|m| !is_placeholder_message(m))
        .map(|m| m.sequence)
        .max()
        .unwrap_or(0);
    // Preserve `prev` insertion order in `prev_slots` with ID and placeholder-key lookups
    // instead of iterating a `BTreeMap` by `id` (which would scramble same-ms pending sends).
    let mut prev_slots: Vec<Option<ChatMessage>> = Vec::with_capacity(prev.len());
    let mut prev_idx_by_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut prev_placeholder_idx_by_key: BTreeMap<String, usize> = BTreeMap::new();
    for msg in prev {
        let matched_idx = prev_idx_by_id.get(&msg.id).copied().or_else(|| {
            placeholder_request_key(&msg).and_then(|k| prev_placeholder_idx_by_key.get(k).copied())
        });
        if let Some(idx) = matched_idx {
            if let Some(existing) = prev_slots[idx].as_mut() {
                let merged_msg = canban_sync::merge_chat_message_monotonic(existing, &msg);
                prev_idx_by_id.insert(merged_msg.id.clone(), idx);
                if let Some(k) = placeholder_request_key(&merged_msg) {
                    prev_placeholder_idx_by_key.insert(k.to_owned(), idx);
                }
                *existing = merged_msg;
            }
        } else {
            let idx = prev_slots.len();
            prev_idx_by_id.insert(msg.id.clone(), idx);
            if let Some(k) = placeholder_request_key(&msg) {
                prev_placeholder_idx_by_key.insert(k.to_owned(), idx);
            }
            prev_slots.push(Some(msg));
        }
    }

    let mut merged: Vec<ChatMessage> = Vec::with_capacity(incoming.len().max(prev_slots.len()));
    let mut incoming_placeholders: Vec<ChatMessage> = Vec::new();
    for inc in incoming {
        if !is_placeholder_message(&inc) {
            if let Some(key) = inc.client_request_key.as_deref() {
                merged.retain(|m| {
                    !(is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key))
                });
                incoming_placeholders.retain(|m| m.client_request_key.as_deref() != Some(key));
            }
            let chosen = prev_idx_by_id
                .remove(&inc.id)
                .and_then(|idx| prev_slots[idx].take())
                .map_or(inc.clone(), |existing| {
                    canban_sync::merge_chat_message_monotonic(&existing, &inc)
                });
            upsert_message_monotonic(&mut merged, chosen);
            continue;
        }
        if let Some(key) = inc.client_request_key.as_deref()
            && (has_confirmed_real_by_key(&merged, key)
                || prev_slots.iter().flatten().any(|m| {
                    !is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key)
                }))
        {
            continue;
        }
        let inc_key = placeholder_request_key(&inc).map(str::to_owned);
        let matched_idx = prev_idx_by_id.get(&inc.id).copied().or_else(|| {
            inc_key
                .as_deref()
                .and_then(|k| prev_placeholder_idx_by_key.get(k).copied())
        });
        if let Some(idx) = matched_idx {
            if prev_slots[idx].as_ref().is_some_and(is_placeholder_message) {
                if let Some(existing) = prev_slots[idx].as_mut() {
                    let merged_msg = canban_sync::merge_chat_message_monotonic(existing, &inc);
                    prev_idx_by_id.insert(merged_msg.id.clone(), idx);
                    if let Some(k) = placeholder_request_key(&merged_msg) {
                        prev_placeholder_idx_by_key.insert(k.to_owned(), idx);
                    }
                    *existing = merged_msg;
                }
            } else {
                prev_idx_by_id.remove(&inc.id);
                let chosen = prev_slots[idx].take().map_or(inc.clone(), |existing| {
                    canban_sync::merge_chat_message_monotonic(&existing, &inc)
                });
                upsert_message_monotonic(&mut merged, chosen);
            }
        } else if let Some(slot) = incoming_placeholders.iter_mut().find(|m| {
            m.id == inc.id
                || (inc_key.is_some() && m.client_request_key.as_deref() == inc_key.as_deref())
        }) {
            *slot = canban_sync::merge_chat_message_monotonic(slot, &inc);
        } else {
            incoming_placeholders.push(inc);
        }
    }

    for leftover in prev_slots.into_iter().flatten() {
        if is_placeholder_message(&leftover) {
            merge_or_push_placeholder(&mut merged, leftover);
        } else if leftover.sequence > max_incoming_seq
            && !merged.iter().any(|m| m.id == leftover.id)
        {
            merged.push(leftover);
        }
    }
    for ph in incoming_placeholders {
        merge_or_push_placeholder(&mut merged, ph);
    }
    sort_chat_messages_preserving_order(&mut merged);
    *messages = merged;
}

fn apply_optimistic_message_replacement(
    messages: &mut Vec<ChatMessage>,
    opt_id: &str,
    req_key: &str,
    msg: &ChatMessage,
) {
    messages.retain(|m| m.id != opt_id && m.client_request_key.as_deref() != Some(req_key));
    upsert_message_monotonic(messages, msg.clone());
    sort_chat_messages_preserving_order(messages);
}

fn apply_offline_message_replacement(
    messages: &mut Vec<ChatMessage>,
    opt_id: &str,
    req_key: &str,
    msg: &ChatMessage,
) {
    if let Some(existing) = messages.iter_mut().find(|m| m.id == msg.id) {
        *existing = canban_sync::merge_chat_message_monotonic(existing, msg);
        messages.retain(|m| {
            m.id == msg.id
                || !(m.id == opt_id
                    || (is_placeholder_message(m)
                        && m.client_request_key.as_deref() == Some(req_key)))
        });
    } else if let Some(slot) = messages.iter_mut().find(|m| {
        m.id == opt_id
            || (is_placeholder_message(m) && m.client_request_key.as_deref() == Some(req_key))
    }) {
        *slot = msg.clone();
    } else {
        messages.push(msg.clone());
    }
    sort_chat_messages_preserving_order(messages);
}

/// Computes the effective settled sequence for `settled_msg`, accounting for concurrent mid-turn
/// `N+1` messages (`RichEmbed`, `ActionCard`, system/workflow notices, or pre-finalization
/// `chat.steer`) without absorbing genuinely newer user/external turns started at or after
/// `settled_msg.updated_at`.
pub(crate) fn compute_settled_turn_sequence(
    snapshot: &Snapshot,
    thread_id: &str,
    messages: &[ChatMessage],
    settled_msg: &ChatMessage,
) -> u64 {
    let is_post_settlement_trigger = |m: &ChatMessage| -> bool {
        if matches!(
            m.sender_kind,
            ChatSenderKind::User | ChatSenderKind::External
        ) {
            !(m.created_at > 0
                && settled_msg.updated_at > 0
                && m.created_at < settled_msg.updated_at)
        } else if m.sender_id.starts_with("schedule:") {
            true
        } else {
            !(m.created_at > 0
                && settled_msg.updated_at > 0
                && m.created_at <= settled_msg.updated_at)
        }
    };

    let post_settlement_bound = messages
        .iter()
        .filter(|m| {
            !is_placeholder_message(m)
                && m.sequence > settled_msg.sequence
                && is_post_settlement_trigger(m)
        })
        .map(|m| m.sequence)
        .min();

    let mut seq = settled_msg.sequence;
    for msg in messages {
        if is_placeholder_message(msg) || msg.sequence <= seq {
            continue;
        }
        if post_settlement_bound.is_some_and(|bound| msg.sequence >= bound) {
            continue;
        }
        if !is_post_settlement_trigger(msg) {
            seq = seq.max(msg.sequence);
        }
    }
    if post_settlement_bound.is_none()
        && let Some(summary) = snapshot.chat_threads.iter().find(|t| t.id == thread_id)
        && summary.last_sequence > seq
        && summary.last_message_at > 0
        && settled_msg.updated_at > 0
        && summary.last_message_at < settled_msg.updated_at
    {
        seq = seq.max(summary.last_sequence);
    }
    seq
}

/// Whether `marker` from a terminal `ChatDelta` supersedes stale `active_acp_state` in `snapshot`.
pub fn snapshot_active_suppressed_by_settled(
    snapshot: &Snapshot,
    thread_id: &str,
    marker: &SettledTurnMarker,
) -> bool {
    let snap_last_seq = snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .map_or(0, |t| t.last_sequence);
    marker.sequence == 0 || snap_last_seq <= marker.sequence
}

/// Clears `ui.chats.settled_turns` entries once `snapshot` has caught up (either no longer active
/// or advanced past the settled turn's sequence into a newer turn), or when the thread has been
/// deleted from `snapshot.chat_threads` and is no longer active.
pub(crate) fn reconcile_settled_turns_with_snapshot(ui: Ui, snapshot: &Snapshot) {
    let Some(mut map) = ui.chats.settled_turns.try_get() else {
        return;
    };
    if map.is_empty() {
        return;
    }
    let before = map.len();
    map.retain(|tid, marker| {
        let snap_active = thread_is_streaming(snapshot, tid, &[]);
        let Some(thread) = snapshot.chat_threads.iter().find(|t| t.id == *tid) else {
            return snap_active;
        };
        if marker.sequence == 0 {
            snap_active
        } else if thread.last_sequence < marker.sequence {
            true
        } else {
            snap_active && thread.last_sequence <= marker.sequence
        }
    });
    if map.len() != before {
        let _ = ui.chats.settled_turns.try_set(map);
    }
}

// ---------------------------------------------------------------------------
// 3. Shared Settlement / Stop / Streaming / Fetch-Skip Predicates
// ---------------------------------------------------------------------------

fn clear_stop_latches(ui: Ui, thread_id: &str) {
    ui.chats.turn_sync.stopping_threads.update(|s| {
        s.remove(thread_id);
    });
    ui.chats.queued_stop_threads.update(|s| {
        s.remove(thread_id);
    });
}

fn prune_confirmed_offline_keys(ui: Ui, thread_id: &str, confirmed_keys: &[String]) {
    if confirmed_keys.is_empty() {
        return;
    }
    ui.chats.offline_queued_messages.update(|m| {
        if let Some(set) = m.get_mut(thread_id) {
            for key in confirmed_keys {
                set.remove(key);
                set.remove(&format!("optimistic:{key}"));
            }
            if set.is_empty() {
                m.remove(thread_id);
            }
        }
    });
}

pub(crate) struct DeltaTurnSettlement<'a> {
    pub thread_id: &'a str,
    pub delta_patch: &'a ChatDeltaPatch,
    pub has_streaming_now: bool,
    pub terminal_settlement: Option<SettledTurnMarker>,
    pub streaming_resumes_id: Option<&'a str>,
    pub clear_stop_intent: bool,
    pub confirmed_request_keys: &'a [String],
}

/// Applies terminal settlement markers, stop-latch clearing, and offline-queue confirmation
/// pruning after a `ChatDelta` is applied to either a cold or initialized thread.
pub(crate) fn apply_delta_turn_settlement(ui: Ui, input: DeltaTurnSettlement<'_>) {
    let thread_id = input.thread_id;
    let has_active_pending_turn = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.contains_key(thread_id));
    if let Some(mut marker) = input.terminal_settlement {
        if !input.has_streaming_now && !has_active_pending_turn {
            if let ChatDeltaPatch::FullMessage { message } = input.delta_patch {
                let computed_seq = ui.snapshot.with_untracked(|snap| {
                    ui.chats.threads.with_untracked(|map| {
                        let msgs = map
                            .get(thread_id)
                            .map(|st| st.messages.as_slice())
                            .unwrap_or(&[]);
                        compute_settled_turn_sequence(snap, thread_id, msgs, message)
                    })
                });
                marker.sequence = marker.sequence.max(computed_seq);
            }
            ui.chats.settled_turns.update(|m| {
                if let Some(prev) = m.get(thread_id) {
                    marker.sequence = marker.sequence.max(prev.sequence);
                }
                m.insert(thread_id.to_owned(), marker);
            });
        }
    } else if let Some(resume_id) = input.streaming_resumes_id {
        ui.chats.settled_turns.update(|m| {
            if m.get(thread_id).is_some_and(|s| s.message_id != resume_id) {
                m.remove(thread_id);
            }
        });
    }
    if input.clear_stop_intent {
        clear_stop_latches(ui, thread_id);
    }
    prune_confirmed_offline_keys(ui, thread_id, input.confirmed_request_keys);
}

/// Pure predicate deciding whether a background `chat.messages.list` fetch can be skipped
/// because the cached thread state is already caught up with `snapshot.chat_threads`.
pub fn should_skip_thread_fetch(
    snapshot: &Snapshot,
    thread_id: &str,
    entry: &ThreadMessagesState,
    pending_turn: bool,
    force_reload: bool,
) -> bool {
    if force_reload || !entry.initialized || pending_turn {
        return false;
    }
    if thread_is_streaming(snapshot, thread_id, &entry.messages) {
        return false;
    }
    snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .is_some_and(|summary| entry.highwater_sequence >= summary.last_sequence)
}

/// UI-aware skip check that also respects `ui.chats.settled_turns` so a stale `active_acp_state`
/// after a terminal `ChatDelta` never forces a redundant `chat.messages.list` fetch.
pub(crate) fn should_skip_thread_fetch_in_ui(
    ui: Ui,
    thread_id: &str,
    entry: &ThreadMessagesState,
    force_reload: bool,
) -> bool {
    let pending_turn = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.contains_key(thread_id));
    if force_reload
        || !entry.initialized
        || pending_turn
        || entry
            .messages
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming)
    {
        return false;
    }
    let settled = ui
        .chats
        .settled_turns
        .with_untracked(|m| m.get(thread_id).cloned());
    ui.snapshot.with_untracked(|snapshot| {
        let suppressed = settled.as_ref().is_some_and(|marker| {
            snapshot_active_suppressed_by_settled(snapshot, thread_id, marker)
        });
        if !suppressed && thread_is_streaming(snapshot, thread_id, &[]) {
            return false;
        }
        snapshot
            .chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .is_some_and(|summary| entry.highwater_sequence >= summary.last_sequence)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadFetchSkipDecision {
    Fetch,
    SkipCaughtUpDuringPendingTurn,
    SkipUseCached,
}

pub(crate) struct ThreadFetchSkipInput<'a> {
    pub thread_id: &'a str,
    pub local_has_streaming: bool,
    pub local_highwater: u64,
    pub hydrated: bool,
    pub active_acp_state: Option<AcpSessionState>,
    pub summary_last_sequence: u64,
    pub must_reload: bool,
}

/// Shared pending-turn fetch-skip invariant used by both Mobile [`evaluate_thread_fetch_skip`]
/// and Desktop [`compute_snapshot_catchup_seq`].
///
/// Only allows skipping a snapshot-driven fetch while `pending` is armed when:
/// - `local_highwater <= pending.baseline_sequence && acp_active` allows at most
///   `baseline_sequence + 1` (the single expected in-flight user message echo); once
///   `local_highwater > baseline_sequence` (user message confirmed) or `!acp_active`, any
///   `summary_last_sequence > local_highwater` is a missed reply/update and must NOT be skipped.
/// - For confirmed native steers, never skip once ACP is no longer active.
pub(crate) fn pending_turn_skips_fetch_for_seq(
    pending: &PendingTurnState,
    local_highwater: u64,
    summary_last_sequence: u64,
    acp_active: bool,
) -> bool {
    let allowed_seq = if local_highwater <= pending.baseline_sequence && acp_active {
        pending.baseline_sequence.saturating_add(1)
    } else {
        local_highwater
    };
    (!pending.is_native_steer || acp_active) && summary_last_sequence <= allowed_seq
}

/// Computes whether a snapshot update requires an incremental `chat.messages.list` catchup
/// for Desktop main and split-pane views, sharing [`pending_turn_skips_fetch_for_seq`] with
/// Mobile's [`evaluate_thread_fetch_skip`].
pub(crate) fn compute_snapshot_catchup_seq(
    snapshot: &Snapshot,
    thread_id: &str,
    host: &str,
    pending: Option<&PendingTurnState>,
    local_initialized: bool,
    local_highwater: u64,
) -> Option<u64> {
    if !local_initialized || snapshot.is_host_offline(host) {
        return None;
    }
    let summary_last_sequence = snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .map(|t| t.last_sequence)?;
    if summary_last_sequence <= local_highwater {
        return None;
    }
    if let Some(pending) = pending {
        let acp_active = thread_active_acp_state(snapshot, thread_id).is_some();
        if pending_turn_skips_fetch_for_seq(
            pending,
            local_highwater,
            summary_last_sequence,
            acp_active,
        ) {
            return None;
        }
    }
    Some(summary_last_sequence)
}

/// Mounts the cross-platform reactive effect that reconciles confirmed native-steer
/// `pending_turns` (`is_native_steer && assistant_message_id.is_none()`) once `snapshot`
/// reports the thread's ACP session settled non-active (`Idle` / `Failed` / `Closed`) and
/// no `Streaming` message remains. Prevents a zero-output native steer on an active or
/// background thread from stranding a stuck spinner or blocking FIFO queue auto-drain,
/// while never pruning an in-flight RPC (`is_native_steer == false`) or a mid-fallback
/// `Interrupted` gap (unless explicitly cancelled).
///
/// Mount once at the top-level shell lifecycle (Desktop `chats::init` and Mobile `mobile::screen`).
pub(crate) fn mount_native_steer_reconcile_effect(ui: Ui) {
    effect(move || {
        let has_native_steer_pending = ui.chats.pending_turns.with(|m| {
            m.values()
                .any(|p| p.is_native_steer && p.assistant_message_id.is_none())
        });
        if !has_native_steer_pending {
            return;
        }
        let to_clear: Vec<String> = ui.chats.pending_turns.with_untracked(|pending_map| {
            ui.snapshot.with(|snap| {
                ui.chats.threads.with(|threads| {
                    pending_map
                        .iter()
                        .filter_map(|(tid, pending)| {
                            if !pending.is_native_steer || pending.assistant_message_id.is_some() {
                                return None;
                            }
                            if thread_active_acp_state(snap, tid).is_some() {
                                return None;
                            }
                            let summary_state = snap
                                .chat_threads
                                .iter()
                                .find(|t| t.id == *tid)
                                .and_then(|t| t.active_acp_state);
                            // Keep armed across the brief `Interrupted` window during native-steer
                            // rejection fallback (`cancel_acp_turn_and_reserve_steer -> prepare_acp_turn`)
                            // unless the user explicitly cancelled this thread.
                            if summary_state == Some(AcpSessionState::Interrupted)
                                && !ui.chats.cancelled_threads.with(|s| s.contains(tid))
                            {
                                return None;
                            }
                            let entry = threads.get(tid)?;
                            let has_streaming = entry
                                .messages
                                .iter()
                                .any(|m| m.status == ChatMessageStatus::Streaming);
                            if has_streaming {
                                return None;
                            }
                            let confirmed_user_msg = entry.messages.iter().any(|m| {
                                !is_placeholder_message(m)
                                    && m.client_request_key.as_deref()
                                        == Some(pending.request_key.as_str())
                            });
                            confirmed_user_msg.then(|| tid.clone())
                        })
                        .collect()
                })
            })
        });
        if !to_clear.is_empty() {
            ui.chats.pending_turns.update(|m| {
                for tid in &to_clear {
                    m.remove(tid);
                }
            });
        }
    });
}

pub(crate) fn evaluate_thread_fetch_skip(
    ui: Ui,
    input: ThreadFetchSkipInput<'_>,
) -> ThreadFetchSkipDecision {
    if input.local_has_streaming {
        return ThreadFetchSkipDecision::Fetch;
    }
    let acp_active = input
        .active_acp_state
        .is_some_and(AcpSessionState::is_active);
    let caught_up_during_turn = !input.must_reload
        && input.hydrated
        && ui.chats.pending_turns.with_untracked(|map| {
            map.get(input.thread_id).is_some_and(|pending| {
                pending_turn_skips_fetch_for_seq(
                    pending,
                    input.local_highwater,
                    input.summary_last_sequence,
                    acp_active,
                )
            })
        });
    if caught_up_during_turn {
        return ThreadFetchSkipDecision::SkipCaughtUpDuringPendingTurn;
    }
    let skip_cached = ui.chats.threads.with_untracked(|map| {
        map.get(input.thread_id).is_some_and(|entry| {
            should_skip_thread_fetch_in_ui(ui, input.thread_id, entry, input.must_reload)
        })
    });
    if skip_cached {
        ThreadFetchSkipDecision::SkipUseCached
    } else {
        ThreadFetchSkipDecision::Fetch
    }
}

fn thread_is_streaming_with_tracking(ui: Ui, thread_id: &str, tracked: bool) -> bool {
    if thread_id.is_empty() {
        return false;
    }
    let pending_turn = if tracked {
        ui.chats.pending_turns.with(|m| m.contains_key(thread_id))
    } else {
        ui.chats
            .pending_turns
            .with_untracked(|m| m.contains_key(thread_id))
    };
    if pending_turn {
        return true;
    }
    let check_msgs = |m: &BTreeMap<String, ThreadMessagesState>| {
        m.get(thread_id).is_some_and(|st| {
            st.messages
                .iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        })
    };
    if if tracked {
        ui.chats.threads.with(check_msgs)
    } else {
        ui.chats.threads.with_untracked(check_msgs)
    } {
        return true;
    }
    let settled = if tracked {
        ui.chats.settled_turns.with(|m| m.get(thread_id).cloned())
    } else {
        ui.chats
            .settled_turns
            .with_untracked(|m| m.get(thread_id).cloned())
    };
    let check_snap = |snap: &Snapshot| {
        if let Some(ref marker) = settled
            && snapshot_active_suppressed_by_settled(snap, thread_id, marker)
        {
            return false;
        }
        thread_is_streaming(snap, thread_id, &[])
    };
    if tracked {
        ui.snapshot.with(check_snap)
    } else {
        ui.snapshot.with_untracked(check_snap)
    }
}

/// Reactive streaming check (subscribes to `pending_turns`, `threads`, `settled_turns`, `snapshot`).
pub fn thread_is_streaming_reactive(ui: Ui, thread_id: &str) -> bool {
    thread_is_streaming_with_tracking(ui, thread_id, true)
}

pub fn thread_is_streaming_in_ui(ui: Ui, thread_id: &str) -> bool {
    thread_is_streaming_with_tracking(ui, thread_id, false)
}

pub fn is_message_offline_queued(ui: Ui, thread_id: &str, msg: &ChatMessage) -> bool {
    ui.chats.offline_queued_messages.with(|m| {
        m.get(thread_id).is_some_and(|set| {
            set.contains(&msg.id)
                || msg
                    .client_request_key
                    .as_deref()
                    .is_some_and(|k| set.contains(k))
        })
    })
}

pub(crate) fn is_optimistic_message_offline_queued(
    ui: Ui,
    thread_id: &str,
    msg: &ChatMessage,
) -> bool {
    let is_user_placeholder = msg.sender_kind == ChatSenderKind::User
        && (msg.id.starts_with("optimistic:") || msg.id.starts_with("offline:"));
    is_user_placeholder
        && (is_message_offline_queued(ui, thread_id, msg)
            || !ui.chats.pending_turns.with(|m| {
                m.get(thread_id).is_some_and(|p| {
                    msg.client_request_key
                        .as_deref()
                        .is_some_and(|k| k == p.request_key)
                })
            }))
}

pub(crate) fn thread_stop_flags_reactive(ui: Ui, thread_id: &str) -> (bool, bool) {
    (
        ui.chats
            .turn_sync
            .stopping_threads
            .with(|s| s.contains(thread_id)),
        ui.chats.queued_stop_threads.with(|s| s.contains(thread_id)),
    )
}

pub(crate) fn is_thread_stopping_reactive(ui: Ui, thread_id: &str) -> bool {
    let (stopping, queued_stop) = thread_stop_flags_reactive(ui, thread_id);
    stopping || queued_stop
}

// ---------------------------------------------------------------------------
// 4. Unified `chat.messages.list` Merge & Streaming->Settled Reconciliation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchPageMode {
    Full { has_more_before: Option<bool> },
    Incremental,
}

pub(crate) struct FetchedMessagesReconcileInput {
    pub thread_id: String,
    pub incoming: Vec<ChatMessage>,
    pub page_mode: FetchPageMode,
    pub fallback_highwater_hint: Option<u64>,
    pub session_usage: Option<Option<SessionTokenUsage>>,
    /// Optional view-local message mirror. When `Some`, local streaming IDs participate in
    /// settlement detection and the mirror is updated directly without bumping `thread_messages_sync`;
    /// when `None`, broadcasts `thread_messages_sync` and updates the thread cache LRU.
    pub local_messages: Option<Signal<Vec<ChatMessage>>>,
}

pub(crate) struct FetchedMessagesReconcileOutcome {
    pub prev_highwater: u64,
    pub new_highwater: u64,
    pub settled_highwater: u64,
    pub has_more_before: bool,
}

/// Authoritative `chat.messages.list` reconciliation shared by Desktop, Native Mobile, and WASM
/// WebUI. Atomically merges incoming messages monotonically, updates highwater/session usage,
/// clears confirmed offline-queued keys, reconciles `pending_turns`, records `settled_turns`
/// (including the stuck-`"Writing…"` guard for already-terminal fetched tails), and clears
/// stop latches once settled.
pub(crate) fn reconcile_fetched_messages(
    ui: Ui,
    input: FetchedMessagesReconcileInput,
) -> Option<FetchedMessagesReconcileOutcome> {
    ui.chats.epoch.try_get()?;
    let tid = input.thread_id;
    let pending_turn = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.get(&tid).cloned());
    let (acp_active, summary_state) = ui.snapshot.with_untracked(|snap| {
        (
            thread_active_acp_state(snap, &tid).is_some(),
            snap.chat_threads
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| t.active_acp_state),
        )
    });
    let native_steer_interrupted_fallback = pending_turn.as_ref().is_some_and(|p| {
        p.is_native_steer
            && p.assistant_message_id.is_none()
            && summary_state == Some(AcpSessionState::Interrupted)
            && !ui
                .chats
                .cancelled_threads
                .with_untracked(|s| s.contains(&tid))
    });

    if let Some(usage_opt) = input.session_usage {
        ui.chats.turn_sync.session_usage.update(|map| {
            if let Some(su) = usage_opt {
                map.insert(tid.clone(), su);
            } else {
                map.remove(&tid);
            }
        });
    }

    let mut confirmed_keys: Vec<String> = Vec::new();
    let mut prev_highwater = 0u64;
    let mut new_highwater = 0u64;
    let mut settled_highwater = 0u64;
    let mut reconciled_has_more_before = false;
    let mut merged_messages: Vec<ChatMessage> = Vec::new();
    let mut clear_pending_turn = false;
    let mut clear_stop_intent = false;
    let mut newly_settled: Option<ChatMessage> = None;
    let mut latest_terminal_assistant: Option<SettledTurnMarker> = None;

    let extra_prev_streaming_ids: Vec<String> = input
        .local_messages
        .map(|sig| {
            sig.with_untracked(|list| {
                list.iter()
                    .filter(|m| {
                        !is_placeholder_message(m)
                            && m.sender_kind != ChatSenderKind::User
                            && m.status == ChatMessageStatus::Streaming
                    })
                    .map(|m| m.id.clone())
                    .collect()
            })
        })
        .unwrap_or_default();

    let matches_pending_assistant =
        |msg: &ChatMessage,
         pending: &PendingTurnState,
         seq_floor: u64,
         allow_placeholder_id: bool| {
            if msg.sender_kind == ChatSenderKind::User {
                return false;
            }
            let is_placeholder = is_placeholder_message(msg);
            let matches_id = (allow_placeholder_id || !is_placeholder)
                && pending
                    .assistant_message_id
                    .as_deref()
                    .is_some_and(|aid| msg.id == aid);
            let strictly_newer = !is_placeholder && msg.sequence > seq_floor;
            matches_id || strictly_newer
        };

    ui.chats.threads.update(|map| {
        let entry = map.entry(tid.clone()).or_default();
        prev_highwater = entry.highwater_sequence;

        let mut prev_streaming_ids = extra_prev_streaming_ids;
        for m in &entry.messages {
            if !is_placeholder_message(m)
                && m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Streaming
                && !prev_streaming_ids.iter().any(|id| id == &m.id)
            {
                prev_streaming_ids.push(m.id.clone());
            }
        }

        let mut saw_real_assistant_in_incoming = false;
        for msg in &input.incoming {
            if let Some(key) = msg.client_request_key.as_deref() {
                confirmed_keys.push(key.to_owned());
            }
            if let Some(ref pending) = pending_turn
                && matches_pending_assistant(
                    msg,
                    pending,
                    prev_highwater.max(pending.baseline_sequence),
                    true,
                )
            {
                saw_real_assistant_in_incoming = true;
            }
        }

        entry.loading = false;
        entry.initialized = true;
        entry.error.clear();

        let is_full_page = matches!(input.page_mode, FetchPageMode::Full { .. });
        let min_incoming_seq = input
            .incoming
            .iter()
            .filter(|m| !is_placeholder_message(m))
            .map(|m| m.sequence)
            .min();
        let prev_max_real_seq = entry
            .messages
            .iter()
            .filter(|m| !is_placeholder_message(m))
            .map(|m| m.sequence)
            .max();
        let preserve_expanded_older = is_full_page
            && entry.history_expanded
            && min_incoming_seq.is_some_and(|min_inc| {
                prev_max_real_seq.is_some_and(|prev_max| prev_max.saturating_add(1) >= min_inc)
            });
        let preserved_older: Vec<ChatMessage> = if preserve_expanded_older {
            let min_inc = min_incoming_seq.unwrap_or(0);
            entry
                .messages
                .iter()
                .filter(|m| !is_placeholder_message(m) && m.sequence < min_inc)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let preserved_has_more_before = entry.has_more_before;

        merge_chat_messages_monotonic(&mut entry.messages, input.incoming, is_full_page);
        if preserve_expanded_older && !preserved_older.is_empty() {
            merge_chat_messages_monotonic(&mut entry.messages, preserved_older, false);
            entry.has_more_before = preserved_has_more_before;
        } else if let FetchPageMode::Full {
            has_more_before: Some(more),
        } = input.page_mode
        {
            if is_full_page && !preserve_expanded_older {
                entry.history_expanded = false;
            }
            entry.has_more_before = more;
        } else if is_full_page && !preserve_expanded_older {
            entry.history_expanded = false;
        }
        let fallback_hw = input
            .fallback_highwater_hint
            .filter(|&seq| seq != u64::MAX)
            .map_or(entry.highwater_sequence, |seq| {
                seq.max(entry.highwater_sequence)
            });
        entry.highwater_sequence = entry
            .messages
            .iter()
            .filter(|m| !is_placeholder_message(m))
            .map(|m| m.sequence)
            .max()
            .unwrap_or(fallback_hw);
        new_highwater = entry.highwater_sequence;
        trim_thread_messages(entry);
        reconciled_has_more_before = entry.has_more_before;
        settled_highwater = settled_highwater_sequence(&entry.messages);

        let has_streaming_after = entry
            .messages
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);

        clear_pending_turn = saw_real_assistant_in_incoming;
        if let Some(ref pending) = pending_turn {
            let saw_matching_or_newer = entry.messages.iter().any(|msg| {
                matches_pending_assistant(msg, pending, pending.baseline_sequence, false)
            });
            let saw_terminal_assistant = entry.messages.iter().any(|msg| {
                msg.status != ChatMessageStatus::Streaming
                    && matches_pending_assistant(msg, pending, pending.baseline_sequence, false)
            });
            let saw_turn_user_msg = entry
                .messages
                .iter()
                .any(|msg| msg.client_request_key.as_deref() == Some(pending.request_key.as_str()));
            let idle_after_turn_start = !acp_active
                && !native_steer_interrupted_fallback
                && !has_streaming_after
                && (pending.assistant_message_id.is_some() || saw_turn_user_msg);
            if saw_matching_or_newer || idle_after_turn_start {
                clear_pending_turn = true;
            }
            if saw_terminal_assistant || idle_after_turn_start {
                clear_stop_intent = true;
            }
        } else if !acp_active && !has_streaming_after {
            clear_stop_intent = true;
        }

        if !prev_streaming_ids.is_empty() && !has_streaming_after {
            newly_settled = entry
                .messages
                .iter()
                .filter(|m| {
                    prev_streaming_ids.iter().any(|id| id == &m.id)
                        && m.status != ChatMessageStatus::Streaming
                })
                .max_by_key(|m| m.sequence)
                .cloned();
        }
        if newly_settled.is_none() && !has_streaming_after {
            latest_terminal_assistant = entry
                .messages
                .iter()
                .rev()
                .find(|m| !is_placeholder_message(m))
                .filter(|m| {
                    m.sender_kind != ChatSenderKind::User
                        && m.status != ChatMessageStatus::Streaming
                })
                .map(|m| SettledTurnMarker {
                    message_id: m.id.clone(),
                    sequence: m.sequence,
                });
        }
        merged_messages = entry.messages.clone();
    });

    if let Some(sig) = input.local_messages
        && !sig.try_set(merged_messages.clone())
    {
        return None;
    }

    if clear_pending_turn {
        ui.chats.pending_turns.update(|m| {
            m.remove(&tid);
        });
    }

    let has_active_pending = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.contains_key(&tid));
    if let Some(settled_msg) = newly_settled {
        if !has_active_pending {
            let settled_seq = ui.snapshot.with_untracked(|snap| {
                compute_settled_turn_sequence(snap, &tid, &merged_messages, &settled_msg)
            });
            ui.chats.settled_turns.update(|m| {
                let seq = m
                    .get(&tid)
                    .map_or(settled_seq, |prev| settled_seq.max(prev.sequence));
                m.insert(
                    tid.clone(),
                    SettledTurnMarker {
                        message_id: settled_msg.id,
                        sequence: seq,
                    },
                );
            });
            clear_stop_intent = true;
        }
    } else if let Some(marker) = latest_terminal_assistant
        && !has_active_pending
    {
        let snap_behind_or_active = acp_active
            || ui.snapshot.with_untracked(|s| {
                s.chat_threads
                    .iter()
                    .find(|t| t.id == tid)
                    .is_none_or(|t| t.last_sequence < marker.sequence)
            });
        if snap_behind_or_active {
            ui.chats.settled_turns.update(|map| {
                if map
                    .get(&tid)
                    .is_none_or(|cur| marker.sequence >= cur.sequence)
                {
                    map.insert(tid.clone(), marker);
                }
            });
        }
    }

    if clear_stop_intent {
        clear_stop_latches(ui, &tid);
    }
    prune_confirmed_offline_keys(ui, &tid, &confirmed_keys);

    if input.local_messages.is_none() {
        notify_thread_messages_synced(ui, &tid);
        touch_thread_lru(ui, &tid);
        evict_chat_thread_cache_lru(ui);
    }

    Some(FetchedMessagesReconcileOutcome {
        prev_highwater,
        new_highwater,
        settled_highwater,
        has_more_before: reconciled_has_more_before,
    })
}

pub(crate) fn merge_older_messages(
    ui: Ui,
    thread_id: &str,
    older: Vec<ChatMessage>,
    has_more_before: bool,
) -> (Vec<ChatMessage>, bool) {
    let mut merged_list = Vec::new();
    let mut effective_has_more = has_more_before;
    ui.chats.threads.update(|map| {
        let entry = map.entry(thread_id.to_owned()).or_default();
        entry.history_expanded = true;
        merge_chat_messages_monotonic(&mut entry.messages, older, false);
        entry.has_more_before = has_more_before;
        trim_thread_messages(entry);
        effective_has_more = entry.has_more_before;
        merged_list = entry.messages.clone();
    });
    notify_thread_messages_synced(ui, thread_id);
    (merged_list, effective_has_more)
}

pub(crate) fn seed_empty_thread_cache(ui: Ui, thread_id: &str) {
    ui.chats.threads.update(|map| {
        map.entry(thread_id.to_owned())
            .or_insert_with(|| ThreadMessagesState {
                initialized: true,
                ..Default::default()
            });
    });
}

pub(crate) fn remove_empty_thread_cache(ui: Ui, thread_id: &str) -> bool {
    let is_empty = ui
        .chats
        .threads
        .with_untracked(|map| map.get(thread_id).is_none_or(|st| st.messages.is_empty()));
    if is_empty {
        ui.chats.threads.update(|map| {
            map.remove(thread_id);
        });
    }
    is_empty
}

pub(crate) fn cached_thread_snapshot(
    ui: Ui,
    thread_id: &str,
) -> Option<(Vec<ChatMessage>, bool, bool, u64)> {
    ui.chats.threads.with_untracked(|map| {
        map.get(thread_id).map(|st| {
            (
                st.messages.clone(),
                st.has_more_before,
                st.initialized,
                st.highwater_sequence,
            )
        })
    })
}

pub(crate) fn cached_thread_messages_reactive(ui: Ui, thread_id: &str) -> Vec<ChatMessage> {
    ui.chats.threads.with(|map| {
        map.get(thread_id)
            .map(|st| st.messages.clone())
            .unwrap_or_default()
    })
}

// ---------------------------------------------------------------------------
// 5. Unified Optimistic Send / Steer / Idempotency / Offline / Rollback
// ---------------------------------------------------------------------------

pub(crate) type SendErrorRollback = Box<dyn FnOnce(String, Option<(String, String)>) + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnDispatchMode {
    Send,
    Steer,
}

impl TurnDispatchMode {
    pub(crate) fn from_method(method: &str) -> Self {
        if method == "chat.steer" {
            Self::Steer
        } else {
            Self::Send
        }
    }

    fn rpc_method(self) -> &'static str {
        match self {
            Self::Send => "chat.send",
            Self::Steer => "chat.steer",
        }
    }
}

pub(crate) fn invalidate_stale_pending_send_key(ui: Ui, thread_id: &str, payload_fp: &str) {
    if let Some(mut key_map) = ui.chats.turn_sync.pending_send_keys_by_thread.try_get()
        && key_map
            .get(thread_id)
            .is_some_and(|(_, fp)| fp != payload_fp)
    {
        key_map.remove(thread_id);
        let _ = ui
            .chats
            .turn_sync
            .pending_send_keys_by_thread
            .try_set(key_map);
    }
    if ui.chats.selected_thread.try_get().as_deref() == Some(thread_id)
        && ui
            .chats
            .turn_sync
            .pending_send_key
            .try_get()
            .flatten()
            .is_some_and(|(_, fp)| fp != payload_fp)
    {
        let _ = ui.chats.turn_sync.pending_send_key.try_set(None);
    }
}

pub(crate) fn clear_pending_send_key(ui: Ui, thread_id: &str) {
    if ui.chats.selected_thread.try_get().as_deref() == Some(thread_id) {
        let _ = ui.chats.turn_sync.pending_send_key.try_set(None);
    }
    remove_signal_map_key(ui.chats.turn_sync.pending_send_keys_by_thread, thread_id);
}

fn clear_pending_send_key_if_matches(ui: Ui, thread_id: &str, req_key: &str) {
    if let Some(mut key_map) = ui.chats.turn_sync.pending_send_keys_by_thread.try_get()
        && key_map.get(thread_id).map(|(k, _)| k.as_str()) == Some(req_key)
    {
        key_map.remove(thread_id);
        let _ = ui
            .chats
            .turn_sync
            .pending_send_keys_by_thread
            .try_set(key_map);
    }
}

pub(crate) fn restore_pending_send_key_if_empty(
    ui: Ui,
    thread_id: &str,
    saved_key: Option<(String, String)>,
    restore_thread_slot: bool,
    restore_selected_slot: bool,
) {
    let Some(key) = saved_key else {
        return;
    };
    if restore_thread_slot
        && let Some(mut key_map) = ui.chats.turn_sync.pending_send_keys_by_thread.try_get()
    {
        key_map
            .entry(thread_id.to_owned())
            .or_insert_with(|| key.clone());
        let _ = ui
            .chats
            .turn_sync
            .pending_send_keys_by_thread
            .try_set(key_map);
    }
    if restore_selected_slot
        && ui
            .chats
            .turn_sync
            .pending_send_key
            .try_get()
            .flatten()
            .is_none()
    {
        let _ = ui.chats.turn_sync.pending_send_key.try_set(Some(key));
    }
}

/// Resolves or mints a content-fingerprinted `client_request_key` for offline/preview paths as
/// well as live [`dispatch_turn_rpc`].
pub(crate) fn resolve_send_request_key(
    ui: Ui,
    thread_id: &str,
    key_prefix: &str,
    payload_fp: &str,
    clear_composer: bool,
    restore_queue: &[QueuedChatMessage],
    now_ms: u64,
) -> String {
    if !clear_composer && !restore_queue.is_empty() {
        return queue_items_request_key(restore_queue)
            .unwrap_or_else(|| ui.chats.next_request_key(key_prefix, now_ms));
    }
    if clear_composer {
        let is_selected = ui.chats.selected_thread.try_get().as_deref() == Some(thread_id);
        let existing = ui
            .chats
            .turn_sync
            .pending_send_keys_by_thread
            .with_untracked(|m| m.get(thread_id).cloned())
            .or_else(|| {
                is_selected
                    .then(|| ui.chats.turn_sync.pending_send_key.get_untracked())
                    .flatten()
            })
            .filter(|(_, fp)| fp == payload_fp)
            .map(|(k, _)| k);
        return existing.unwrap_or_else(|| {
            let k = ui.chats.next_request_key(key_prefix, now_ms);
            let entry = (k.clone(), payload_fp.to_owned());
            ui.chats.turn_sync.pending_send_keys_by_thread.update(|m| {
                m.insert(thread_id.to_owned(), entry.clone());
            });
            if is_selected {
                ui.chats.turn_sync.pending_send_key.set(Some(entry));
            }
            k
        });
    }
    ui.chats.next_request_key(key_prefix, now_ms)
}

pub(crate) struct TurnDispatchRequest {
    pub thread_id: String,
    pub host_id: Option<String>,
    pub mode: TurnDispatchMode,
    pub text: String,
    pub images: Vec<ChatImageAttachment>,
    pub request_key: String,
    pub saved_pending_send_key: Option<(String, String)>,
    pub now_ms: u64,
    pub restore_queue: Vec<QueuedChatMessage>,
    /// When `Some((sender_kind, sender_id))`, pushes an optimistic streaming assistant placeholder on ACK.
    pub assistant_placeholder_sender: Option<(ChatSenderKind, String)>,
    /// Optional view-local message mirror kept in lockstep alongside `ui.chats.threads[tid]`.
    /// When `None`, broadcasts `thread_messages_sync` and updates the thread cache LRU.
    pub local_messages: Option<Signal<Vec<ChatMessage>>>,
    pub on_optimistic_armed: Option<Box<dyn FnOnce() + 'static>>,
    pub on_needs_fallback_reload: Option<Box<dyn FnOnce(String) + 'static>>,
    pub on_error_rollback: Option<SendErrorRollback>,
}

struct TurnSettlementContext {
    thread_id: String,
    opt_id: String,
    request_key: String,
    assistant_placeholder_sender: Option<(ChatSenderKind, String)>,
    local_messages: Option<Signal<Vec<ChatMessage>>>,
}

impl TurnSettlementContext {
    fn notify_and_evict_lru(&self) -> bool {
        self.local_messages.is_none()
    }
}

/// Executes the complete optimistic `chat.send` / `chat.steer` turn lifecycle: clears prior
/// stop/cancel/settlement latches, inserts the 0ms user placeholder + `PendingTurnState`,
/// dispatches the concurrent RPC, settles `offline_queued` / `optimistic_online` / committed
/// receipts (including native-steer arming), and rolls back cleanly on error.
pub(crate) fn dispatch_turn_rpc(ui: Ui, req: TurnDispatchRequest) {
    let TurnDispatchRequest {
        thread_id,
        host_id,
        mode,
        text,
        images,
        request_key,
        saved_pending_send_key,
        now_ms,
        restore_queue,
        assistant_placeholder_sender,
        local_messages,
        on_optimistic_armed,
        on_needs_fallback_reload,
        on_error_rollback,
    } = req;

    let mut params = json!({
        "thread_id": thread_id,
        "text": text,
        "client_request_key": request_key,
    });
    if let Some(h) = host_id {
        params["host_id"] = json!(h);
    }
    if !images.is_empty() {
        let encoded: Vec<Value> = images
            .iter()
            .map(ChatImageAttachment::to_rpc_json)
            .collect();
        params["images"] = Value::Array(encoded);
    }

    remove_signal_set_key(ui.chats.cancelled_threads, &thread_id);
    ui.chats.settled_turns.update(|m| {
        m.remove(&thread_id);
    });
    clear_stop_latches(ui, &thread_id);
    ui.chats.clear_suppress_next_drain(&thread_id);

    let opt_id = format!("optimistic:{request_key}");
    let mut opt_parts = Vec::new();
    if !text.trim().is_empty() {
        opt_parts.push(ChatContentPart::Text {
            text: text.trim().to_owned(),
        });
    }
    for img in &images {
        opt_parts.push(ChatContentPart::Image {
            name: img.name.clone(),
            mime_type: img.mime_type.clone(),
            data_base64: img.data_base64.clone(),
            width: None,
            height: None,
        });
    }
    let opt_msg = ChatMessage {
        id: opt_id.clone(),
        thread_id: thread_id.clone(),
        sequence: u64::MAX,
        client_request_key: Some(request_key.clone()),
        sender_kind: ChatSenderKind::User,
        sender_id: "user".into(),
        profile_id: None,
        external_sender: None,
        parts: opt_parts,
        status: ChatMessageStatus::Completed,
        created_at: now_ms,
        updated_at: now_ms,
    };

    let local_baseline = local_messages
        .map(|sig| {
            sig.with_untracked(|list| {
                list.iter()
                    .filter(|m| !is_placeholder_message(m))
                    .map(|m| m.sequence)
                    .max()
                    .unwrap_or(0)
            })
        })
        .unwrap_or(0);
    let cached_highwater = ui
        .chats
        .threads
        .with_untracked(|map| map.get(&thread_id).map_or(0, |st| st.highwater_sequence));
    let snap_seq = ui.snapshot.with_untracked(|s| {
        s.chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .map_or(0, |t| t.last_sequence)
    });
    ui.chats.pending_turns.update(|m| {
        m.insert(
            thread_id.clone(),
            PendingTurnState {
                started_at_ms: now_ms,
                request_key: request_key.clone(),
                assistant_message_id: None,
                baseline_sequence: cached_highwater.max(snap_seq).max(local_baseline),
                is_native_steer: false,
            },
        );
    });

    if let Some(sig) = local_messages {
        sig.update(|list| {
            if !list.iter().any(|m| m.id == opt_msg.id) {
                list.push(opt_msg.clone());
            }
        });
    }
    ui.chats.threads.update(|map| {
        let entry = map.entry(thread_id.clone()).or_default();
        if !entry.messages.iter().any(|m| m.id == opt_msg.id) {
            entry.messages.push(opt_msg);
        }
        entry.initialized = true;
        trim_thread_messages(entry);
    });
    if local_messages.is_none() {
        notify_thread_messages_synced(ui, &thread_id);
        touch_thread_lru(ui, &thread_id);
        evict_chat_thread_cache_lru(ui);
    }
    if let Some(cb) = on_optimistic_armed {
        cb();
    }

    let ctx = TurnSettlementContext {
        thread_id,
        opt_id,
        request_key,
        assistant_placeholder_sender,
        local_messages,
    };
    dispatch_complete_concurrent(ui, mode.rpc_method(), params, move |res| match res {
        Ok(val) => {
            let needs_reload = settle_send_rpc_ok(ui, &ctx, &val);
            if needs_reload && let Some(cb) = on_needs_fallback_reload {
                cb(ctx.thread_id);
            }
        }
        Err(err) => {
            rollback_send_rpc_err(ui, &ctx, restore_queue);
            if let Some(cb) = on_error_rollback {
                cb(err.clone(), saved_pending_send_key);
            }
            ui.notify_error(format!("Failed to send message: {err}"));
        }
    });
}

fn settle_send_rpc_ok(ui: Ui, ctx: &TurnSettlementContext, val: &Value) -> bool {
    let tid = ctx.thread_id.as_str();
    let opt_id = ctx.opt_id.as_str();
    let req_key = ctx.request_key.as_str();
    let notify_and_evict_lru = ctx.notify_and_evict_lru();

    if is_true_offline_queued(val) {
        ui.chats.mark_suppress_next_drain(tid);
        if ui.chats.epoch.try_get().is_some() {
            ui.chats.pending_turns.update(|m| {
                if m.get(tid).is_some_and(|p| p.request_key == req_key) {
                    m.remove(tid);
                }
            });
            let mut hydrated_offline = false;
            if let Ok(msg) = serde_json::from_value::<ChatMessage>(val["message"].clone()) {
                let msg_id = msg.id.clone();
                if let Some(sig) = ctx.local_messages
                    && let Some(mut list) = sig.try_get()
                {
                    apply_offline_message_replacement(&mut list, opt_id, req_key, &msg);
                    let _ = sig.try_set(list);
                }
                ui.chats.threads.update(|map| {
                    let entry = map.entry(tid.to_owned()).or_default();
                    apply_offline_message_replacement(&mut entry.messages, opt_id, req_key, &msg);
                    entry.initialized = true;
                    trim_thread_messages(entry);
                });
                ui.chats.offline_queued_messages.update(|m| {
                    let set = m.entry(tid.to_owned()).or_default();
                    set.insert(msg_id);
                    set.insert(req_key.to_owned());
                });
                hydrated_offline = true;
            } else {
                ui.chats.offline_queued_messages.update(|m| {
                    let set = m.entry(tid.to_owned()).or_default();
                    set.insert(opt_id.to_owned());
                    set.insert(req_key.to_owned());
                });
            }
            if notify_and_evict_lru {
                if hydrated_offline {
                    notify_thread_messages_synced(ui, tid);
                }
                touch_thread_lru(ui, tid);
                evict_chat_thread_cache_lru(ui);
            }
        }
        clear_pending_send_key_if_matches(ui, tid, req_key);
        return false;
    }

    if val["optimistic_online"] == true {
        clear_pending_send_key_if_matches(ui, tid, req_key);
        return false;
    }

    let assistant_message_id = val["assistant_message_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_native_steer = val["native_steer"].as_bool() == Some(true);
    let parsed_msg = serde_json::from_value::<ChatMessage>(val["message"].clone()).ok();
    let hydrated_user_seq = parsed_msg
        .as_ref()
        .filter(|m| m.sequence != u64::MAX)
        .map(|m| m.sequence);

    let mut hydrated = false;
    let mut already_has_post_steer_assistant = false;

    if let Some(ref msg) = parsed_msg
        && let Some(sig) = ctx.local_messages
        && let Some(mut list) = sig.try_get()
    {
        apply_optimistic_message_replacement(&mut list, opt_id, req_key, msg);
        if let Some(seq) = hydrated_user_seq {
            already_has_post_steer_assistant = list.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && !is_placeholder_message(m)
                    && m.sequence > seq
            });
        }
        let _ = sig.try_set(list);
    }

    if ui.chats.epoch.try_get().is_some() {
        let should_push_assistant_placeholder = ctx.assistant_placeholder_sender.is_some()
            && assistant_message_id.is_some()
            && ui
                .chats
                .pending_turns
                .with_untracked(|m| m.get(tid).is_some_and(|p| p.request_key == req_key))
            && !ui
                .chats
                .cancelled_threads
                .with_untracked(|s| s.contains(tid));

        ui.chats.threads.update(|map| {
            let entry = map.entry(tid.to_owned()).or_default();
            if let Some(ref msg) = parsed_msg {
                apply_optimistic_message_replacement(&mut entry.messages, opt_id, req_key, msg);
                entry.highwater_sequence = entry
                    .messages
                    .iter()
                    .filter(|m| !is_placeholder_message(m))
                    .map(|m| m.sequence)
                    .max()
                    .unwrap_or(entry.highwater_sequence);
                entry.initialized = true;
                hydrated = true;
            }
            if let Some(seq) = hydrated_user_seq
                && !already_has_post_steer_assistant
            {
                already_has_post_steer_assistant = entry.messages.iter().any(|m| {
                    m.sender_kind != ChatSenderKind::User
                        && !is_placeholder_message(m)
                        && m.sequence > seq
                });
            }
            if should_push_assistant_placeholder
                && let Some(ref aid) = assistant_message_id
                && let Some((placeholder_kind, placeholder_sender_id)) =
                    ctx.assistant_placeholder_sender.as_ref()
                && !entry.messages.iter().any(|m| m.id == *aid)
            {
                let now_reply = ui.now_ms();
                entry.messages.push(ChatMessage {
                    id: aid.clone(),
                    thread_id: tid.to_owned(),
                    sequence: u64::MAX,
                    client_request_key: None,
                    sender_kind: *placeholder_kind,
                    sender_id: placeholder_sender_id.clone(),
                    profile_id: None,
                    external_sender: None,
                    parts: Vec::new(),
                    status: ChatMessageStatus::Streaming,
                    created_at: now_reply,
                    updated_at: now_reply,
                });
                entry.initialized = true;
            }
            trim_thread_messages(entry);
        });

        ui.chats.offline_queued_messages.update(|m| {
            if let Some(set) = m.get_mut(tid) {
                set.remove(opt_id);
                set.remove(req_key);
                if set.is_empty() {
                    m.remove(tid);
                }
            }
        });

        if let Some(aid) = assistant_message_id {
            ui.chats.pending_turns.update(|m| {
                if let Some(pending) = m.get_mut(tid)
                    && pending.request_key == req_key
                {
                    pending.assistant_message_id = Some(aid);
                }
            });
        } else if is_native_steer && !already_has_post_steer_assistant {
            ui.chats.pending_turns.update(|m| {
                if let Some(pending) = m.get_mut(tid)
                    && pending.request_key == req_key
                {
                    if let Some(seq) = hydrated_user_seq {
                        pending.baseline_sequence = pending.baseline_sequence.max(seq);
                    }
                    pending.assistant_message_id = None;
                    pending.is_native_steer = true;
                }
            });
        } else {
            ui.chats.pending_turns.update(|m| {
                if m.get(tid).is_some_and(|p| p.request_key == req_key) {
                    m.remove(tid);
                }
            });
        }

        if notify_and_evict_lru {
            notify_thread_messages_synced(ui, tid);
            touch_thread_lru(ui, tid);
            evict_chat_thread_cache_lru(ui);
        }
        clear_pending_send_key_if_matches(ui, tid, req_key);
    }

    !hydrated
}

fn rollback_send_rpc_err(
    ui: Ui,
    ctx: &TurnSettlementContext,
    restore_queue: Vec<QueuedChatMessage>,
) {
    let tid = ctx.thread_id.as_str();
    let opt_id = ctx.opt_id.as_str();
    let req_key = ctx.request_key.as_str();
    ui.chats.mark_suppress_next_drain(tid);
    if ui.chats.epoch.try_get().is_some() {
        ui.chats.pending_turns.update(|m| {
            if m.get(tid).is_some_and(|p| p.request_key == req_key) {
                m.remove(tid);
            }
        });
        ui.chats.threads.update(|map| {
            if let Some(entry) = map.get_mut(tid) {
                entry.messages.retain(|m| m.id != opt_id);
            }
        });
        if ctx.notify_and_evict_lru() {
            notify_thread_messages_synced(ui, tid);
        }
    }
    if let Some(sig) = ctx.local_messages
        && let Some(mut list) = sig.try_get()
    {
        list.retain(|m| m.id != opt_id);
        let _ = sig.try_set(list);
    }
    if !restore_queue.is_empty()
        && let Some(mut q) = ui.chats.queued_messages.try_get()
    {
        let entry = q.entry(tid.to_owned()).or_default();
        let mut restored = restore_queue;
        restored.append(entry);
        *entry = restored;
        let _ = ui.chats.queued_messages.try_set(q);
    }
}

/// Synchronizes `pending_turns` metadata when a WebUI `optimistic_online` / outbox
/// `chat.send` or `chat.steer` mutation finishes replaying on the server.
///
/// Matches strictly on `pending.request_key == request_key` so a late replay receipt
/// never clobbers a newer turn on the same thread, and reconciles cleanly if the
/// assistant message is already present or settled in `ui.chats.threads[tid]`.
pub(crate) fn apply_chat_outbox_applied(
    ui: Ui,
    host_id: &str,
    thread_id: &str,
    request_key: &str,
    assistant_message_id: Option<String>,
    native_steer: bool,
    user_message_sequence: Option<u64>,
) {
    let req_key = request_key.trim();
    if req_key.is_empty() || ui.chats.epoch.try_get().is_none() {
        return;
    }
    let qualified_tid = super::state::resolve_event_thread_key(ui, host_id, thread_id);
    if qualified_tid.is_empty() {
        return;
    }

    let current_pending = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.get(&qualified_tid).cloned());
    let Some(pending) = current_pending.filter(|p| p.request_key == req_key) else {
        return;
    };

    let effective_baseline = user_message_sequence.map_or(pending.baseline_sequence, |seq| {
        pending.baseline_sequence.max(seq)
    });

    if let Some(aid) = assistant_message_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        let assistant_already_in_cache = ui.chats.threads.with_untracked(|map| {
            map.get(&qualified_tid).is_some_and(|entry| {
                entry
                    .messages
                    .iter()
                    .any(|m| !is_placeholder_message(m) && m.id == aid)
            })
        });
        ui.chats.pending_turns.update(|m| {
            if let Some(slot) = m.get_mut(&qualified_tid)
                && slot.request_key == req_key
            {
                if assistant_already_in_cache {
                    m.remove(&qualified_tid);
                } else {
                    slot.assistant_message_id = Some(aid);
                }
            }
        });
    } else if native_steer {
        let already_has_post_steer_assistant = ui.chats.threads.with_untracked(|map| {
            map.get(&qualified_tid).is_some_and(|entry| {
                entry.messages.iter().any(|m| {
                    m.sender_kind != ChatSenderKind::User
                        && !is_placeholder_message(m)
                        && m.sequence > effective_baseline
                })
            })
        });
        ui.chats.pending_turns.update(|m| {
            if let Some(slot) = m.get_mut(&qualified_tid)
                && slot.request_key == req_key
            {
                if already_has_post_steer_assistant {
                    m.remove(&qualified_tid);
                } else {
                    slot.baseline_sequence = effective_baseline;
                    slot.assistant_message_id = None;
                    slot.is_native_steer = true;
                }
            }
        });
    } else {
        ui.chats.pending_turns.update(|m| {
            if m.get(&qualified_tid)
                .is_some_and(|p| p.request_key == req_key)
            {
                m.remove(&qualified_tid);
            }
        });
    }
}

/// Rolls back optimistic chat state when a WebUI `optimistic_online` / outbox
/// `chat.send` or `chat.steer` mutation fails permanently on the server
/// (`PermanentFailed` or `Conflict`).
///
/// Clears `pending_turns[tid]` ONLY when `pending.request_key == request_key`, removes
/// the matching `optimistic:<key>` / `client_request_key` placeholder from
/// `ui.chats.threads[tid]`, and surfaces the error via `ui.notify_error(...)`.
pub(crate) fn apply_chat_outbox_failed(
    ui: Ui,
    host_id: &str,
    thread_id: &str,
    request_key: &str,
    error: &str,
) {
    let req_key = request_key.trim();
    if req_key.is_empty() || ui.chats.epoch.try_get().is_none() {
        return;
    }
    let qualified_tid = super::state::resolve_event_thread_key(ui, host_id, thread_id);
    if qualified_tid.is_empty() {
        return;
    }

    let opt_id = format!("optimistic:{req_key}");
    let mut removed_pending = false;
    ui.chats.pending_turns.update(|m| {
        if m.get(&qualified_tid)
            .is_some_and(|p| p.request_key == req_key)
        {
            m.remove(&qualified_tid);
            removed_pending = true;
        }
    });

    let mut removed_placeholder = false;
    ui.chats.threads.update(|map| {
        if let Some(entry) = map.get_mut(&qualified_tid) {
            let before = entry.messages.len();
            entry.messages.retain(|m| {
                !(m.id == opt_id
                    || (is_placeholder_message(m)
                        && m.client_request_key.as_deref() == Some(req_key)))
            });
            removed_placeholder = entry.messages.len() != before;
        }
    });

    ui.chats.offline_queued_messages.update(|m| {
        if let Some(set) = m.get_mut(&qualified_tid) {
            set.remove(&opt_id);
            set.remove(req_key);
            if set.is_empty() {
                m.remove(&qualified_tid);
            }
        }
    });

    clear_pending_send_key_if_matches(ui, &qualified_tid, req_key);

    if removed_pending {
        ui.chats.mark_suppress_next_drain(&qualified_tid);
    }
    if removed_placeholder || removed_pending {
        notify_thread_messages_synced(ui, &qualified_tid);
    }

    let trimmed_err = error.trim();
    if !trimmed_err.is_empty() {
        ui.notify_error(format!("Failed to send message: {trimmed_err}"));
    }
}

// ---------------------------------------------------------------------------
// 6. Unified Per-Thread FIFO Queue, Auto-Drain & Cleanup
// ---------------------------------------------------------------------------

pub(crate) fn queued_messages_for_thread(ui: Ui, thread_id: &str) -> Vec<QueuedChatMessage> {
    ui.chats
        .queued_messages
        .with(|q| q.get(thread_id).cloned().unwrap_or_default())
}

pub(crate) fn enqueue_queued_message(
    ui: Ui,
    thread_id: &str,
    text: String,
    images: Vec<ChatImageAttachment>,
    now_ms: u64,
) -> QueuedChatMessage {
    let item = QueuedChatMessage {
        id: ui.chats.next_request_key("queue", now_ms),
        text,
        images,
    };
    let tid = thread_id.to_owned();
    let item_clone = item.clone();
    ui.chats.queued_messages.update(|q| {
        q.entry(tid).or_default().push(item_clone);
    });
    item
}

pub(crate) fn pop_queued_head(ui: Ui, thread_id: &str) -> Option<QueuedChatMessage> {
    let mut popped = None;
    ui.chats.queued_messages.update(|q| {
        if let Some(items) = q.get_mut(thread_id) {
            if !items.is_empty() {
                popped = Some(items.remove(0));
            }
            if items.is_empty() {
                q.remove(thread_id);
            }
        }
    });
    popped
}

pub(crate) fn pop_queued_message_by_id(
    ui: Ui,
    thread_id: &str,
    item_id: &str,
) -> Option<QueuedChatMessage> {
    let mut popped = None;
    ui.chats.queued_messages.update(|q| {
        if let Some(items) = q.get_mut(thread_id) {
            if let Some(pos) = items.iter().position(|it| it.id == item_id) {
                popped = Some(items.remove(pos));
            }
            if items.is_empty() {
                q.remove(thread_id);
            }
        }
    });
    popped
}

pub(crate) fn remove_queued_message_by_id(ui: Ui, thread_id: &str, item_id: &str) {
    ui.chats.queued_messages.update(|q| {
        if let Some(items) = q.get_mut(thread_id) {
            items.retain(|it| it.id != item_id);
            if items.is_empty() {
                q.remove(thread_id);
            }
        }
    });
}

/// Drains all queued messages for `thread_id`, combining text with `"\n\n"` and flattening
/// attachments for an immediate `chat.steer` dispatch, alongside the original `restore_items`.
pub(crate) fn take_all_queued_for_steer(
    ui: Ui,
    thread_id: &str,
) -> Option<(String, Vec<ChatImageAttachment>, Vec<QueuedChatMessage>)> {
    let items = ui
        .chats
        .queued_messages
        .with_untracked(|q| q.get(thread_id).cloned().unwrap_or_default());
    if items.is_empty() {
        return None;
    }
    ui.chats.queued_messages.update(|q| {
        q.remove(thread_id);
    });
    let restore_items = items.clone();
    let combined_text = items
        .iter()
        .map(|i| i.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let combined_images: Vec<ChatImageAttachment> =
        items.into_iter().flat_map(|i| i.images).collect();
    Some((combined_text, combined_images, restore_items))
}

/// Auto-drain gate invoked on a genuine `streaming: true -> false` transition when no Stop is in
/// flight or queued. Enforces `pending_turns`, `suppress_next_drain`, and `cancelled_threads`
/// guards before popping the FIFO head.
pub(crate) fn try_auto_drain_next_queued(ui: Ui, thread_id: &str) -> Option<QueuedChatMessage> {
    if ui
        .chats
        .pending_turns
        .with_untracked(|m| m.contains_key(thread_id))
        || ui.chats.take_suppress_next_drain(thread_id)
        || ui
            .chats
            .cancelled_threads
            .with_untracked(|s| s.contains(thread_id))
    {
        return None;
    }
    pop_queued_head(ui, thread_id)
}

fn remove_signal_map_key<V: Clone + 'static>(sig: Signal<BTreeMap<String, V>>, key: &str) {
    if let Some(mut map) = sig.try_get() {
        map.remove(key);
        let _ = sig.try_set(map);
    }
}

fn remove_signal_set_key(sig: Signal<BTreeSet<String>>, key: &str) {
    if let Some(mut set) = sig.try_get() {
        set.remove(key);
        let _ = sig.try_set(set);
    }
}

/// Removes all per-thread turn, queue, draft, idempotency, and config-queue state for `tid`.
pub(crate) fn clear_thread_turn_state(ui: Ui, tid: &str) {
    let _ = ui.chats.turn_sync.thread_config_queue.try_with(|q| {
        q.clear_thread(tid);
    });
    remove_signal_map_key(ui.chats.threads, tid);
    remove_signal_map_key(ui.chats.pending_turns, tid);
    remove_signal_map_key(ui.chats.settled_turns, tid);
    remove_signal_set_key(ui.chats.turn_sync.stopping_threads, tid);
    remove_signal_set_key(ui.chats.queued_stop_threads, tid);
    remove_signal_set_key(ui.chats.cancelled_threads, tid);
    remove_signal_set_key(ui.chats.syncing_threads, tid);
    remove_signal_map_key(ui.chats.offline_queued_messages, tid);
    remove_signal_map_key(ui.chats.queued_messages, tid);
    remove_signal_map_key(ui.chats.composer.drafts_by_thread, tid);
    remove_signal_map_key(ui.chats.turn_sync.pending_send_keys_by_thread, tid);
    remove_signal_map_key(ui.chats.composer.images_by_thread, tid);
}
