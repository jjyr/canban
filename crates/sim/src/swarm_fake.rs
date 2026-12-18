//! Deterministic in-memory [`SwarmObservationSource`] for DST (`SimSwarmSource`).
//!
//! Zero OS filesystem I/O, zero wall-clock reads (strictly honors `now_ms`), with
//! deterministic fault controls (scoped failpoints `acp.swarm.sidecar_torn_read` and
//! `acp.swarm.crash_mid_swarm`, delayed visibility, and real-format `agy` JSON/JSONL fixture
//! parsing through `canban_runtimes::agy_swarm`).

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Result, bail};
use canban_runtimes::{
    ObservedSwarmBoardMessage, ObservedSwarmMember, ObservedSwarmSnapshot,
    ObservedWorkerTranscriptPage, SwarmObservationSource, is_agy_backend,
    parse_agy_swarm_snapshot_from_files, parse_agy_transcript_jsonl,
};
use canban_types::{AgentRunStatus, ChildTranscriptItem, Failpoints, SwarmPlanStep, SwarmStatus};

/// Scoped failpoint: simulate a torn trailing JSONL line on swarm sidecar reads.
///
/// When raw `agy` files are configured, truncates the final line of `board.jsonl` mid-JSON before
/// feeding it to the production `parse_agy_board_jsonl` parser so recovery on the next poll is
/// verified end-to-end with zero duplicates and zero lost sequences.
pub const FP_ACP_SWARM_SIDECAR_TORN_READ: &str = "acp.swarm.sidecar_torn_read";

/// Scoped failpoint: inject a mid-swarm observation failure simulating daemon/sidecar crash.
pub const FP_ACP_SWARM_CRASH_MID_SWARM: &str = "acp.swarm.crash_mid_swarm";

#[derive(Clone, Debug, Default)]
struct AgyRawSwarmFixture {
    swarm_json: Option<String>,
    members_json: Option<String>,
    board_jsonl: Option<String>,
    plan_json: Option<String>,
    raw_worker_transcripts: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default)]
struct SimSwarmRecord {
    snapshot: ObservedSwarmSnapshot,
    worker_transcripts: BTreeMap<String, Vec<ChildTranscriptItem>>,
    agy_raw: Option<AgyRawSwarmFixture>,
    visible_after_ms: u64,
    torn_read_remaining: u32,
}

fn tear_last_non_empty_jsonl_line(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let Some(last_idx) = lines.iter().rposition(|l| !l.trim().is_empty()) else {
        return raw.to_owned();
    };
    let mut out = String::with_capacity(raw.len());
    for (idx, line) in lines.iter().enumerate() {
        if idx == last_idx {
            // Truncate halfway through the JSON object so it is guaranteed incomplete JSON.
            let half = (line.len() / 2).clamp(1, line.len().saturating_sub(1));
            let mut cut = half;
            while cut > 0 && !line.is_char_boundary(cut) {
                cut -= 1;
            }
            out.push_str(&line[..cut]);
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Deterministic, thread-safe in-memory [`SwarmObservationSource`] injected into simulated
/// [`canban_app_server::AppServer`] hosts.
#[derive(Debug)]
pub struct SimSwarmSource {
    swarms: Mutex<BTreeMap<(String, String), SimSwarmRecord>>,
    failpoints: Arc<Failpoints>,
    observe_calls: AtomicU64,
    transcript_calls: AtomicU64,
}

impl Default for SimSwarmSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SimSwarmSource {
    pub fn new() -> Self {
        Self::with_failpoints(Failpoints::shared())
    }

    pub fn with_failpoints(failpoints: Arc<Failpoints>) -> Self {
        Self {
            swarms: Mutex::new(BTreeMap::new()),
            failpoints,
            observe_calls: AtomicU64::new(0),
            transcript_calls: AtomicU64::new(0),
        }
    }

    pub fn observe_call_count(&self) -> u64 {
        self.observe_calls.load(Ordering::SeqCst)
    }

    pub fn transcript_call_count(&self) -> u64 {
        self.transcript_calls.load(Ordering::SeqCst)
    }

    /// Seeds or replaces real-format `agy` swarm JSON/JSONL buffers (`swarm.json`, `members.json`,
    /// `board.jsonl`, `plan.json`) parsed via `canban_runtimes::agy_swarm` on every poll.
    pub fn set_agy_raw_files(
        &self,
        provider_session_id: &str,
        swarm_json: Option<String>,
        members_json: Option<String>,
        board_jsonl: Option<String>,
        plan_json: Option<String>,
    ) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry(("agy".to_owned(), provider_session_id.to_owned()))
            .or_default();
        let raw = entry
            .agy_raw
            .get_or_insert_with(AgyRawSwarmFixture::default);
        raw.swarm_json = swarm_json;
        raw.members_json = members_json;
        raw.board_jsonl = board_jsonl;
        raw.plan_json = plan_json;
    }

    /// Updates only `members.json` inside an existing raw `agy` fixture.
    pub fn set_agy_raw_members(&self, provider_session_id: &str, members_json: String) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry(("agy".to_owned(), provider_session_id.to_owned()))
            .or_default();
        let raw = entry
            .agy_raw
            .get_or_insert_with(AgyRawSwarmFixture::default);
        raw.members_json = Some(members_json);
    }

    /// Appends a single JSONL line to `board.jsonl` inside a raw `agy` fixture.
    pub fn append_agy_raw_board_line(&self, provider_session_id: &str, line: &str) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry(("agy".to_owned(), provider_session_id.to_owned()))
            .or_default();
        let raw = entry
            .agy_raw
            .get_or_insert_with(AgyRawSwarmFixture::default);
        let buf = raw.board_jsonl.get_or_insert_with(String::new);
        if !buf.is_empty() && !buf.ends_with('\n') {
            buf.push('\n');
        }
        buf.push_str(line);
        buf.push('\n');
    }

    /// Sets raw real-format `agy` worker `transcript.jsonl` content for `child_session_id`.
    pub fn set_agy_raw_worker_transcript(
        &self,
        provider_session_id: &str,
        child_session_id: &str,
        transcript_jsonl: String,
    ) {
        let mut map = self.swarms.lock().unwrap();
        let entry = map
            .entry(("agy".to_owned(), provider_session_id.to_owned()))
            .or_default();
        let raw = entry
            .agy_raw
            .get_or_insert_with(AgyRawSwarmFixture::default);
        raw.raw_worker_transcripts
            .insert(child_session_id.to_owned(), transcript_jsonl);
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

    /// Simulates an abrupt host reboot on the swarm sidecar: marks all active swarm runs/workers
    /// dead (`Cancelled` / `Stopped`), updates raw `agy` JSON fixtures accordingly, and optionally
    /// arms one torn sidecar read (`torn_read_remaining = 1`) for the first post-boot poll.
    pub fn on_host_reboot(&self, tear_sidecar: bool) {
        let mut map = self.swarms.lock().unwrap();
        for entry in map.values_mut() {
            if matches!(
                entry.snapshot.status,
                SwarmStatus::Active | SwarmStatus::Waiting
            ) {
                entry.snapshot.status = SwarmStatus::Cancelled;
            }
            for member in &mut entry.snapshot.members {
                if !matches!(
                    member.status,
                    AgentRunStatus::Completed
                        | AgentRunStatus::Failed
                        | AgentRunStatus::Cancelled
                        | AgentRunStatus::Stopped
                ) {
                    member.status = AgentRunStatus::Stopped;
                }
            }
            if let Some(ref mut raw) = entry.agy_raw {
                if let Some(ref mut swarm_json) = raw.swarm_json
                    && let Ok(mut val) = serde_json::from_str::<serde_json::Value>(swarm_json)
                {
                    if let Some(obj) = val.as_object_mut()
                        && matches!(
                            obj.get("status").and_then(|v| v.as_str()),
                            Some("active" | "waiting" | "running")
                        )
                    {
                        obj.insert("status".to_owned(), serde_json::json!("cancelled"));
                    }
                    if let Ok(serialized) = serde_json::to_string(&val) {
                        *swarm_json = serialized;
                    }
                }
                if let Some(ref mut members_json) = raw.members_json
                    && let Ok(mut val) = serde_json::from_str::<serde_json::Value>(members_json)
                {
                    let update_member = |m: &mut serde_json::Map<String, serde_json::Value>| {
                        for key in ["state", "status"] {
                            if matches!(
                                m.get(key).and_then(|v| v.as_str()),
                                Some("working" | "running" | "waiting" | "active" | "pending_init")
                            ) {
                                m.insert(key.to_owned(), serde_json::json!("stopped"));
                            }
                        }
                    };
                    if let Some(arr) = val.as_array_mut() {
                        for item in arr {
                            if let Some(obj) = item.as_object_mut() {
                                update_member(obj);
                            }
                        }
                    } else if let Some(obj) = val.as_object_mut() {
                        if let Some(arr) = obj.get_mut("members").and_then(|v| v.as_array_mut()) {
                            for item in arr {
                                if let Some(m) = item.as_object_mut() {
                                    update_member(m);
                                }
                            }
                        } else {
                            for item in obj.values_mut() {
                                if let Some(m) = item.as_object_mut() {
                                    update_member(m);
                                }
                            }
                        }
                    }
                    if let Ok(serialized) = serde_json::to_string(&val) {
                        *members_json = serialized;
                    }
                }
            }
            if tear_sidecar {
                entry.torn_read_remaining = entry.torn_read_remaining.max(1);
            }
        }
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

        if let Err(reason) = self.failpoints.check(FP_ACP_SWARM_CRASH_MID_SWARM) {
            bail!("failpoint {FP_ACP_SWARM_CRASH_MID_SWARM}: {reason}");
        }

        let mut map = self.swarms.lock().unwrap();
        let key = if is_agy_backend(backend_kind) {
            ("agy".to_owned(), provider_session_id.to_owned())
        } else {
            (backend_kind.to_owned(), provider_session_id.to_owned())
        };
        let Some(entry) = map.get_mut(&key) else {
            return Ok(None);
        };
        if now_ms < entry.visible_after_ms {
            return Ok(None);
        }
        if entry.torn_read_remaining > 0 {
            entry.torn_read_remaining -= 1;
            bail!("simulated torn JSONL read on swarm sidecar");
        }

        let tear_trailing = self
            .failpoints
            .check(FP_ACP_SWARM_SIDECAR_TORN_READ)
            .is_err();

        // Real-format `agy` JSON/JSONL fixture path: runs the exact production parser.
        if let Some(ref raw) = entry.agy_raw {
            let torn_board = if tear_trailing {
                raw.board_jsonl
                    .as_deref()
                    .map(tear_last_non_empty_jsonl_line)
            } else {
                None
            };
            let board_ref = torn_board.as_deref().or(raw.board_jsonl.as_deref());
            return parse_agy_swarm_snapshot_from_files(
                provider_session_id,
                raw.swarm_json.as_deref(),
                raw.members_json.as_deref(),
                board_ref,
                raw.plan_json.as_deref(),
                after_board_seq,
                now_ms,
            );
        }

        if entry.snapshot.swarm_ref.is_empty() {
            return Ok(None);
        }
        let mut snap = entry.snapshot.clone();
        if tear_trailing && !snap.board_messages.is_empty() {
            snap.board_messages.pop();
            snap.board_head_seq = snap
                .board_messages
                .last()
                .map(|m| m.seq)
                .unwrap_or(after_board_seq);
        }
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
        let key = if is_agy_backend(backend_kind) {
            ("agy".to_owned(), provider_session_id.to_owned())
        } else {
            (backend_kind.to_owned(), provider_session_id.to_owned())
        };
        let Some(entry) = map.get(&key) else {
            return Ok(None);
        };
        if now_ms < entry.visible_after_ms {
            return Ok(None);
        }
        if let Some(ref raw) = entry.agy_raw
            && let Some(raw_jsonl) = raw.raw_worker_transcripts.get(child_session_id)
        {
            return Ok(Some(parse_agy_transcript_jsonl(
                child_session_id,
                raw_jsonl,
                after_sequence,
                before_sequence,
                limit,
                now_ms,
            )));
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
