//! Deterministic in-memory [`SwarmObservationSource`] for DST (`SimSwarmSource`).
//!
//! Zero OS filesystem I/O, zero wall-clock reads (strictly honors `now_ms`), with
//! deterministic fault controls (delayed visibility, torn JSONL read simulation, and
//! out-of-order board delivery) ready for Stage 2 & Stage 3 DST scenarios.

use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Result, bail};
use canban_runtimes::{
    ObservedSwarmBoardMessage, ObservedSwarmMember, ObservedSwarmSnapshot,
    ObservedWorkerTranscriptPage, SwarmObservationSource,
};
use canban_types::{ChildTranscriptItem, SwarmPlanStep, SwarmStatus};

#[derive(Clone, Debug, Default)]
struct SimSwarmRecord {
    snapshot: ObservedSwarmSnapshot,
    worker_transcripts: BTreeMap<String, Vec<ChildTranscriptItem>>,
    visible_after_ms: u64,
    torn_read_remaining: u32,
}

/// Deterministic, thread-safe in-memory [`SwarmObservationSource`] injected into simulated
/// [`canban_app_server::AppServer`] hosts.
#[derive(Debug, Default)]
pub struct SimSwarmSource {
    swarms: Mutex<BTreeMap<(String, String), SimSwarmRecord>>,
    observe_calls: AtomicU64,
    transcript_calls: AtomicU64,
}

impl SimSwarmSource {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe_call_count(&self) -> u64 {
        self.observe_calls.load(Ordering::SeqCst)
    }

    pub fn transcript_call_count(&self) -> u64 {
        self.transcript_calls.load(Ordering::SeqCst)
    }

    /// Seeds or replaces the observed swarm metadata for `(backend_kind, provider_session_id)`.
    pub fn upsert_swarm(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        swarm_ref: impl Into<String>,
        title: impl Into<String>,
        status: SwarmStatus,
        plan_steps: Vec<SwarmPlanStep>,
    ) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry((backend_kind.to_owned(), provider_session_id.to_owned()))
            .or_default();
        entry.snapshot.swarm_ref = swarm_ref.into();
        entry.snapshot.title = title.into();
        entry.snapshot.status = status;
        entry.snapshot.plan_steps = plan_steps;
    }

    /// Upserts a worker roster entry by `member.name`.
    pub fn upsert_member(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        member: ObservedSwarmMember,
    ) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry((backend_kind.to_owned(), provider_session_id.to_owned()))
            .or_default();
        if let Some(existing) = entry
            .snapshot
            .members
            .iter_mut()
            .find(|m| m.name == member.name)
        {
            *existing = member;
        } else {
            entry.snapshot.members.push(member);
        }
    }

    /// Appends a board message (idempotent by `seq`) and updates `board_head_seq`.
    pub fn push_board_message(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        msg: ObservedSwarmBoardMessage,
    ) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry((backend_kind.to_owned(), provider_session_id.to_owned()))
            .or_default();
        if !entry
            .snapshot
            .board_messages
            .iter()
            .any(|m| m.seq == msg.seq)
        {
            entry.snapshot.board_head_seq = entry.snapshot.board_head_seq.max(msg.seq);
            entry.snapshot.board_messages.push(msg);
            entry.snapshot.board_messages.sort_by_key(|m| m.seq);
        }
    }

    /// Appends a transcript item for `child_session_id`.
    pub fn push_worker_transcript_item(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        child_session_id: &str,
        item: ChildTranscriptItem,
    ) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry((backend_kind.to_owned(), provider_session_id.to_owned()))
            .or_default();
        let list = entry
            .worker_transcripts
            .entry(child_session_id.to_owned())
            .or_default();
        list.push(item);
        list.sort_by_key(|i| i.sequence);
    }

    /// Arms deterministic delayed visibility (`observe_swarm` returns `Ok(None)` until `now_ms >= visible_after_ms`).
    pub fn set_visible_after_ms(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        visible_after_ms: u64,
    ) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry((backend_kind.to_owned(), provider_session_id.to_owned()))
            .or_default();
        entry.visible_after_ms = visible_after_ms;
    }

    /// Arms `count` consecutive torn-read errors on `observe_swarm` to test sidecar resilience.
    pub fn arm_torn_reads(&self, backend_kind: &str, provider_session_id: &str, count: u32) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry((backend_kind.to_owned(), provider_session_id.to_owned()))
            .or_default();
        entry.torn_read_remaining = count;
    }
}

impl SwarmObservationSource for SimSwarmSource {
    fn observe_swarm(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        after_board_seq: u64,
        now_ms: u64,
    ) -> Result<Option<ObservedSwarmSnapshot>> {
        self.observe_calls.fetch_add(1, Ordering::SeqCst);
        let mut map = self.swarms.lock().unwrap();
        let Some(entry) = map.get_mut(&(backend_kind.to_owned(), provider_session_id.to_owned()))
        else {
            return Ok(None);
        };
        if now_ms < entry.visible_after_ms {
            return Ok(None);
        }
        if entry.torn_read_remaining > 0 {
            entry.torn_read_remaining -= 1;
            bail!("simulated torn JSONL read on swarm sidecar");
        }
        if entry.snapshot.swarm_ref.is_empty() {
            return Ok(None);
        }
        let mut snap = entry.snapshot.clone();
        snap.board_messages.retain(|m| m.seq > after_board_seq);
        Ok(Some(snap))
    }

    fn read_worker_transcript(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        child_session_id: &str,
        after_sequence: Option<u64>,
        before_sequence: Option<u64>,
        limit: usize,
        now_ms: u64,
    ) -> Result<Option<ObservedWorkerTranscriptPage>> {
        self.transcript_calls.fetch_add(1, Ordering::SeqCst);
        let map = self.swarms.lock().unwrap();
        let Some(entry) = map.get(&(backend_kind.to_owned(), provider_session_id.to_owned()))
        else {
            return Ok(None);
        };
        if now_ms < entry.visible_after_ms {
            return Ok(None);
        }
        let Some(all) = entry.worker_transcripts.get(child_session_id) else {
            return Ok(None);
        };
        let capped = limit.clamp(1, 200);
        let (items, has_more) = if let Some(after) = after_sequence {
            let filtered: Vec<ChildTranscriptItem> =
                all.iter().filter(|i| i.sequence > after).cloned().collect();
            let has_more = filtered.len() > capped;
            (filtered.into_iter().take(capped).collect(), has_more)
        } else if let Some(before) = before_sequence {
            let filtered: Vec<ChildTranscriptItem> = all
                .iter()
                .filter(|i| i.sequence < before)
                .cloned()
                .collect();
            let has_more = filtered.len() > capped;
            let start = filtered.len().saturating_sub(capped);
            (filtered[start..].to_vec(), has_more)
        } else {
            let has_more = all.len() > capped;
            let start = all.len().saturating_sub(capped);
            (all[start..].to_vec(), has_more)
        };
        Ok(Some(ObservedWorkerTranscriptPage {
            child_session_id: child_session_id.to_owned(),
            items,
            has_more,
        }))
    }
}
