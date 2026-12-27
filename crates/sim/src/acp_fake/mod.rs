//! Wire-level deterministic ACP agent fake driving real [`canban_acp::AcpStdioClient`]
//! and [`canban_acp::CodexAppServerSession`] over `tokio::io::duplex`.
//!
//! Because both production subprocesses and `SimAcpTransport` run through the real JSON-RPC 2.0
//! wire clients, DST exercises the exact same newline-delimited wire parser, partial-line buffer,
//! request/response correlator, interleaved `session/update` + `session/request_permission`
//! router, `session/cancel` race handling, malformed-line recovery, and mid-stream EOF handling.
//!
//! Partitioned by protocol ownership:
//! - [`mod.rs`](self): failpoints, shared transport state (`SimAcpState`, `SimAcpTransport`),
//!   wire framing/RAII guards, and scripted subagent turn builders.
//! - [`acp_v1`]: ACP v1 stdio JSON-RPC server loop and subagent/tool update frame helpers.
//! - [`codex`]: Codex app-server JSON-RPC protocol loop and Codex notification/prompt helpers.

mod acp_v1;
mod codex;

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use canban_acp::{
    AcpJsonRpcId, AcpLaunchConfig, AcpMcpServerConfig, AcpPermissionOption, AcpPermissionResponse,
    AcpStdioClient, AgentTransport, BoxFuture, CodexAppServerSession, StructuredSession,
};
use canban_types::{Clock, Failpoints, IdGen};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWriteExt, DuplexStream},
    sync::mpsc,
};

/// Failpoint: split outbound ACP JSON-RPC lines into small partial byte chunks before `\n`.
pub const FP_ACP_PARTIAL_CHUNKS: &str = "acp.partial_chunks";
/// Failpoint: interleave `session/update` notifications and a `session/request_permission`
/// server-to-client request inside `session/prompt`.
pub const FP_ACP_INTERLEAVE_PERMISSION: &str = "acp.interleave_permission";
/// Failpoint: yield during `session/prompt` so a racing `session/cancel` notification can
/// interrupt the turn cleanly with `stopReason: "cancelled"`.
pub const FP_ACP_CANCEL_RACE: &str = "acp.cancel_race";
/// Failpoint: emit a malformed JSON line mid-stream before continuing with valid frames.
pub const FP_ACP_MALFORMED_JSON: &str = "acp.malformed_json";
/// Failpoint: emit a partial streaming chunk and abruptly drop the duplex stream (EOF/crash).
pub const FP_ACP_MID_STREAM_EOF: &str = "acp.mid_stream_eof";
/// Failpoint: reject `session/load` with JSON-RPC `-32601` to exercise `session/new` fallback.
pub const FP_ACP_LOAD_UNSUPPORTED: &str = "acp.load_unsupported";
/// Failpoint: reject `session/set_model` with JSON-RPC `-32601` to exercise session rotation fallback.
pub const FP_ACP_SET_MODEL_UNSUPPORTED: &str = "acp.set_model_unsupported";
/// Failpoint: reject `session/set_mode` with JSON-RPC `-32601` to exercise session rotation fallback.
pub const FP_ACP_SET_MODE_UNSUPPORTED: &str = "acp.set_mode_unsupported";
/// Failpoint: inject a transient JSON-RPC error when fetching a Codex child thread transcript
/// (`thread/read` or `thread/items/list`).
pub const FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT: &str = "acp.subagent.transcript_fetch_fault";
/// Failpoint: reorder ACP `session/update` frames so child steps arrive BEFORE their parent
/// subagent spawn frame (orphan-child-first provisional merge).
pub const FP_ACP_SUBAGENT_ORPHAN_CHILD_FIRST: &str = "acp.subagent.orphan_child_first";
/// Failpoint: duplicate and deliver out-of-order subagent/child `session/update` frames
/// (including replaying early `running` frames after `completed`) to verify idempotency and
/// terminal-state monotonicity.
pub const FP_ACP_SUBAGENT_DUPLICATE_AND_OUT_OF_ORDER: &str =
    "acp.subagent.duplicate_and_out_of_order";
/// Failpoint: inject a mid-child `session/request_permission` tagged with
/// `_meta.claudeCode.parentToolUseId` referencing an active subagent run mid-turn.
pub const FP_ACP_SUBAGENT_PERMISSION_MID_CHILD: &str = "acp.subagent.permission_mid_child";
/// Failpoint: when `session/cancel` interrupts `session/prompt`, reply with a standard JSON-RPC
/// `-32800` Request Cancelled error (keeping the warm process alive) instead of `Ok(stopReason: "cancelled")`.
pub const FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR: &str = "acp.cancel_returns_jsonrpc_error";
/// Failpoint: reject native Codex `turn/steer` with JSON-RPC `-32002` (`ActiveTurnNotSteerable`)
/// to exercise automatic fallback to cancel-then-prompt.
pub const FP_ACP_NATIVE_STEER_REJECT: &str = "acp.native_steer_reject";
/// Failpoint: emit an in-flight pre-steer P1 `agent_message_chunk` (or Codex
/// `item/agentMessage/delta`) right as a native steer (`Agy` concurrent `session/prompt` or
/// `Codex` `turn/steer`) arrives — both when the steer is accepted and right before it is
/// rejected (`-32603` / `-32002`).
pub const FP_ACP_INFLIGHT_PRE_STEER_CHUNK: &str = "acp.inflight_pre_steer_chunk";
/// Failpoint: emit a post-cancel trailing `session/update` right after `session/prompt`
/// settles with `stopReason: "cancelled"` (mirroring `pi-acp` abort flush race, BUG-P3).
pub const FP_ACP_POST_CANCEL_TRAILING_UPDATE: &str = "acp.post_cancel_trailing_update";
/// Failpoint: fail `AgentTransport::connect` immediately with a simulated spawn crash error.
pub const FP_ACP_EOF_ON_CONNECT: &str = "acp.eof.connect";
/// Failpoint: drop duplex stream (EOF) during `initialize`.
pub const FP_ACP_EOF_ON_INITIALIZE: &str = "acp.eof.initialize";
/// Failpoint: drop duplex stream (EOF) during `session/load`.
pub const FP_ACP_EOF_ON_SESSION_LOAD: &str = "acp.eof.session_load";
/// Failpoint: drop duplex stream (EOF) during `session/set_model`.
pub const FP_ACP_EOF_ON_SET_MODEL: &str = "acp.eof.set_model";
/// Failpoint: emit `session/request_permission` and immediately drop duplex stream (EOF).
pub const FP_ACP_EOF_WAITING_PERMISSION: &str = "acp.eof.waiting_permission";

const DEFAULT_DUPLEX_CAPACITY: usize = 4096;
const DEFAULT_PARTIAL_CHUNK_BYTES: usize = 11;

/// Recorded state of a simulated ACP session persisted across reconnects for `session/load`.
#[derive(Clone, Debug, PartialEq)]
pub struct SimAcpSessionRecord {
    pub session_id: String,
    pub cwd: String,
    pub mcp_servers: Vec<AcpMcpServerConfig>,
    pub meta: Option<Value>,
    pub prompt_history: Vec<String>,
    pub image_blocks: Vec<(String, String)>,
    /// Historical `session/update` payloads emitted on earlier turns, replayed by `session/load`
    /// ahead of the JSON-RPC response per the ACP specification.
    pub replay_history: Vec<Value>,
    pub load_count: usize,
    pub cancelled: bool,
    pub current_model: Option<String>,
    pub current_mode: Option<String>,
    pub created_at_ms: u64,
    pub last_active_ms: u64,
}

/// Optional permission prompt injected during a scripted ACP turn.
#[derive(Clone, Debug, PartialEq)]
pub struct SimAcpPermissionSpec {
    pub tool_call: Value,
    pub options: Vec<AcpPermissionOption>,
}

impl Default for SimAcpPermissionSpec {
    fn default() -> Self {
        Self {
            tool_call: json!({
                "toolCallId": "tc-sim-1",
                "title": "Run workspace tool",
                "kind": "execute",
            }),
            options: vec![
                AcpPermissionOption {
                    option_id: "allow_once".to_owned(),
                    name: "Allow once".to_owned(),
                    kind: "allow_once".to_owned(),
                },
                AcpPermissionOption {
                    option_id: "reject_once".to_owned(),
                    name: "Reject".to_owned(),
                    kind: "reject_once".to_owned(),
                },
            ],
        }
    }
}

/// Scripted behavior for a single `session/prompt` turn on [`SimAcpTransport`].
#[derive(Clone, Debug, PartialEq)]
pub struct SimAcpScriptedTurn {
    pub updates: Vec<Value>,
    pub permission_request: Option<SimAcpPermissionSpec>,
    pub stop_reason: String,
    pub inject_malformed_line: bool,
    pub inject_mid_stream_eof: bool,
    pub partial_chunk_bytes: Option<usize>,
    pub cancel_race_yields: usize,
    /// Optional deterministic virtual-clock delay before emitting the very first update chunk
    /// (used to verify `Agy` prompt-steer startup ordering barriers).
    pub pre_first_chunk_delay_ms: u64,
    /// Optional deterministic virtual-clock delay between emitted update chunks.
    pub inter_chunk_delay_ms: u64,
    /// Optional deterministic virtual-clock delay after receiving `session/cancel` before
    /// replying with `cancelled` (simulates slow upstream LLM/network cancellation latency).
    pub cancel_settle_delay_ms: u64,
    /// Optional in-flight P1 `agent_message_chunk` text emitted right as a native steer arrives
    /// (both before accepting steer and right before rejecting with `-32603` / `-32002`).
    pub inflight_pre_steer_chunk: Option<String>,
    /// Optional trailing `session/update` frames emitted right AFTER `session/prompt` settles
    /// with `stopReason: "cancelled"` (mirroring `pi-acp` abort flush race, BUG-P3).
    pub post_cancel_trailing_updates: Vec<Value>,
    /// Optional custom `usage` payload returned in `session/prompt` result (or fallback for
    /// Codex when `codex_token_usage_steps` is empty).
    pub usage: Option<Value>,
    /// Optional scripted Codex `thread/tokenUsage/updated` `tokenUsage` payloads emitted during
    /// a Codex turn prior to `turn/completed`. When non-empty, `turn/completed` omits `usage`
    /// to match real `codex app-server` wire behavior.
    pub codex_token_usage_steps: Vec<Value>,
}

impl Default for SimAcpScriptedTurn {
    fn default() -> Self {
        Self {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Simulated ACP response." }
            })],
            permission_request: None,
            stop_reason: "end_turn".to_owned(),
            inject_malformed_line: false,
            inject_mid_stream_eof: false,
            partial_chunk_bytes: None,
            cancel_race_yields: 0,
            pre_first_chunk_delay_ms: 0,
            inter_chunk_delay_ms: 0,
            cancel_settle_delay_ms: 0,
            inflight_pre_steer_chunk: None,
            post_cancel_trailing_updates: Vec::new(),
            usage: None,
            codex_token_usage_steps: Vec::new(),
        }
    }
}

/// Wire-level telemetry recorded for every ACP `session/prompt` or Codex `turn/start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimAcpPromptTelemetry {
    pub session_id: String,
    pub acp_session_id: String,
    pub thread_id: Option<String>,
    pub trigger_message_id: Option<String>,
    pub client_request_key: Option<String>,
    pub prompt_seq: u64,
    pub prompt_received_at_ms: u64,
    pub completed_at_ms: Option<u64>,
    pub chunk_emitted_at_ms: Vec<u64>,
    pub turn_index: usize,
    pub system_prompt_text: Option<String>,
    pub prompt_blocks: Vec<String>,
    pub prompt_bytes: usize,
    pub system_prompt_bytes: usize,
}

/// Wire-level telemetry recorded for every Codex `turn/steer` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimAcpSteerTelemetry {
    pub child_session_id: String,
    pub expected_turn_id: String,
    pub client_request_key: Option<String>,
    pub text: String,
    pub received_at_ms: u64,
}

/// Aggregated ACP wire payload metrics across turns/hosts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimAcpPayloadSummary {
    pub total_turns: usize,
    pub fresh_turns: usize,
    pub warm_turns: usize,
    pub total_prompt_bytes: usize,
    pub total_system_prompt_bytes: usize,
    pub max_prompt_bytes: usize,
}

impl SimAcpPayloadSummary {
    pub fn record(&mut self, rec: &SimAcpPromptTelemetry) {
        self.total_turns += 1;
        if rec.turn_index == 0 {
            self.fresh_turns += 1;
        } else {
            self.warm_turns += 1;
        }
        self.total_prompt_bytes += rec.prompt_bytes;
        self.total_system_prompt_bytes += rec.system_prompt_bytes;
        self.max_prompt_bytes = self.max_prompt_bytes.max(rec.prompt_bytes);
    }

    pub fn merge(&mut self, other: &Self) {
        self.total_turns += other.total_turns;
        self.fresh_turns += other.fresh_turns;
        self.warm_turns += other.warm_turns;
        self.total_prompt_bytes += other.total_prompt_bytes;
        self.total_system_prompt_bytes += other.total_system_prompt_bytes;
        self.max_prompt_bytes = self.max_prompt_bytes.max(other.max_prompt_bytes);
    }

    pub fn avg_prompt_bytes(&self) -> usize {
        self.total_prompt_bytes
            .checked_div(self.total_turns)
            .unwrap_or(0)
    }
}

/// Turn metadata tracked for a simulated Codex child thread (`thread/turns/list`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SimCodexChildTurn {
    pub id: String,
    pub status: String,
}

/// Simulated Codex v0.174 child thread backing `thread/read`, `thread/turns/list`,
/// `thread/items/list`, `turn/steer`, `turn/interrupt`, `thread/unsubscribe`, and `thread/resume`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SimCodexChildThread {
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub depth: u8,
    pub agent_role: Option<String>,
    pub agent_nickname: Option<String>,
    pub agent_path: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub status: String,
    pub turns: Vec<SimCodexChildTurn>,
    pub items: Vec<Value>,
    pub steered_messages: Vec<String>,
    pub interrupted_count: usize,
    pub unsubscribed_count: usize,
    pub resumed_count: usize,
    /// When > 0, child `turn/start` emits this many child-thread streaming notifications
    /// (`item/agentMessage/delta`, `item/started` commandExecution, `turn/plan/updated`)
    /// to test child-stream isolation and idle-parent `run_reader` non-deadlock (>512).
    pub emit_stream_burst_on_start: usize,
}

/// Controls what happens to persisted ACP disk sessions during a simulated full-host reboot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AcpDiskSessionSurvival {
    /// Persisted ACP session files survive the OS reboot so `session/load` succeeds.
    #[default]
    Preserve,
    /// Persisted ACP session files are wiped/missing so `session/load` fails with `-32002`.
    DropSessions,
    /// The ACP backend rejects `session/load` with `-32601` (unsupported) after reboot.
    RejectLoadUnsupported,
}

/// Unsolicited server-to-client ACP wire action injected into a live warm `SimAcpTransport`
/// session outside any active `session/prompt` turn (e.g., async swarm wakeup updates,
/// idle permission requests, high-volume bursts, or idle EOF/close).
#[derive(Clone, Debug)]
pub enum SimAcpUnsolicitedAction {
    /// Emit a `session/update` notification for the session.
    SessionUpdate(Value),
    /// Emit a `session/request_permission` request (the agent reads and records the client's
    /// JSON-RPC response on the wire, and emits `after_response_updates` if approved).
    PermissionRequest {
        spec: SimAcpPermissionSpec,
        after_response_updates: Vec<Value>,
    },
    /// Emit a malformed JSON line (triggers `AcpEvent::ProtocolError`).
    MalformedLine(String),
    /// Abruptly close the agent's duplex writer (triggers `AcpEvent::Closed` / EOF).
    CloseStream,
}

/// Kind of parent-session content part emitted on the ACP wire by [`SimAcpTransport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimAcpEmittedPartKind {
    Text,
    Thought,
    ToolCall,
}

/// A parent/coordinator content part (`agent_message_chunk`, `agent_thought_chunk`, or
/// parent `tool_call`) emitted over the ACP wire by [`SimAcpTransport`], used by the universal
/// session completeness and causal-ordering oracle to verify zero silently swallowed replies
/// and strict causal message sequence order across Conversation, Task, and Bot threads.
#[derive(Clone, Debug)]
pub struct SimAcpEmittedReply {
    pub session_id: String,
    pub thread_id: Option<String>,
    pub trigger_message_id: Option<String>,
    pub client_request_key: Option<String>,
    pub prompt_seq: u64,
    pub is_steer_reply: bool,
    pub emitted_at_ms: u64,
    pub kind: SimAcpEmittedPartKind,
    pub text: String,
    pub tool_call_id: Option<String>,
    pub expected_tool_status: Option<String>,
    pub expected_tool_output_markers: Vec<String>,
    pub pre_steer_inflight: bool,
    pub steer_trigger_message_id: Option<String>,
    pub steer_client_request_key: Option<String>,
    pub unsolicited: bool,
    pub tainted: bool,
    pub conn_crashed: bool,
}

/// Trailing `session/update` emitted AFTER a cancelled `session/prompt` settled with
/// `stopReason: "cancelled"` (e.g., `pi-acp` abort flush). Used by the oracle to assert
/// zero ghost `ChatMessage` rows are created from post-cancel trailing updates (BUG-P3).
#[derive(Clone, Debug)]
pub struct SimAcpPostCancelTrailing {
    pub session_id: String,
    pub thread_id: Option<String>,
    pub prompt_seq: u64,
    pub emitted_at_ms: u64,
    pub kind: SimAcpEmittedPartKind,
    pub text: String,
    pub tool_call_id: Option<String>,
    pub was_started_before_cancel: bool,
}

/// Inspectable shared state for [`SimAcpTransport`].
#[derive(Debug, Default)]
pub struct SimAcpState {
    pub sessions: BTreeMap<String, SimAcpSessionRecord>,
    pub codex_child_threads: BTreeMap<String, SimCodexChildThread>,
    pub scripted_turns: VecDeque<SimAcpScriptedTurn>,
    pub unsolicited_senders: BTreeMap<String, mpsc::UnboundedSender<SimAcpUnsolicitedAction>>,
    pub last_live_session_id: Option<String>,
    pub hold_merge_queue_turns: bool,
    pub reject_load_unsupported: bool,
    pub connections: usize,
    pub launched_configs: Vec<AcpLaunchConfig>,
    pub received_requests: Vec<(String, Value)>,
    pub received_image_blocks: Vec<(String, String)>,
    pub received_cancels: Vec<String>,
    pub received_permission_responses: Vec<(AcpJsonRpcId, AcpPermissionResponse)>,
    pub prompt_telemetry: Vec<SimAcpPromptTelemetry>,
    pub steer_telemetry: Vec<SimAcpSteerTelemetry>,
    pub active_prompts_by_thread: BTreeMap<String, usize>,
    pub max_concurrent_prompts_by_thread: BTreeMap<String, usize>,
    pub handshake_delay_ms: u64,
    pub active_processes: usize,
    pub max_concurrent_processes: usize,
    pub native_steer_count: usize,
    pub prompt_steer_count: usize,
    pub available_models: Option<Vec<Value>>,
    pub codex_model_list_page_size: Option<usize>,
    pub codex_thread_start_defaults: Option<(Option<String>, Option<String>)>,
    pub emitted_parent_replies: Vec<SimAcpEmittedReply>,
    pub post_cancel_trailing_emissions: Vec<SimAcpPostCancelTrailing>,
    pub next_connection_id: u64,
    pub active_connections: std::collections::BTreeSet<u64>,
    pub active_session_by_conn: BTreeMap<u64, String>,
    pub tainted_connections: std::collections::BTreeSet<u64>,
    pub session_prompt_seq: BTreeMap<String, u64>,
    pub tainted_turns: std::collections::BTreeSet<(String, u64)>,
}

impl SimAcpState {
    fn next_prompt_seq(&mut self, session_id: &str) -> u64 {
        let seq = self
            .session_prompt_seq
            .entry(session_id.to_owned())
            .or_insert(0);
        *seq += 1;
        *seq
    }

    fn taint_turn(&mut self, session_id: &str, prompt_seq: u64) {
        self.tainted_turns
            .insert((session_id.to_owned(), prompt_seq));
        for reply in &mut self.emitted_parent_replies {
            if reply.session_id == session_id && reply.prompt_seq == prompt_seq {
                reply.tainted = true;
            }
        }
    }

    fn taint_turns(&mut self, session_id: &str, prompt_seqs: &[u64]) {
        for &seq in prompt_seqs {
            self.taint_turn(session_id, seq);
        }
    }

    fn taint_unsolicited_for_session(&mut self, session_id: &str) {
        for reply in &mut self.emitted_parent_replies {
            if reply.session_id == session_id && reply.unsolicited {
                reply.tainted = true;
            }
        }
    }
}

/// Wire-level deterministic [`AgentTransport`] driving real [`AcpStdioClient`] over
/// `tokio::io::duplex` with injected [`Clock`], [`IdGen`], and [`Failpoints`].
#[derive(Clone)]
pub struct SimAcpTransport {
    backend_name: String,
    clock: Arc<dyn Clock>,
    id_gen: Arc<dyn IdGen>,
    failpoints: Arc<Failpoints>,
    state: Arc<Mutex<SimAcpState>>,
    duplex_capacity: usize,
}

impl std::fmt::Debug for SimAcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimAcpTransport")
            .field("backend_name", &self.backend_name)
            .field("duplex_capacity", &self.duplex_capacity)
            .finish_non_exhaustive()
    }
}

impl SimAcpTransport {
    pub fn new(
        backend_name: impl Into<String>,
        clock: Arc<dyn Clock>,
        id_gen: Arc<dyn IdGen>,
        failpoints: Arc<Failpoints>,
    ) -> Self {
        Self {
            backend_name: backend_name.into(),
            clock,
            id_gen,
            failpoints,
            state: Arc::new(Mutex::new(SimAcpState::default())),
            duplex_capacity: DEFAULT_DUPLEX_CAPACITY,
        }
    }

    pub fn with_duplex_capacity(mut self, bytes: usize) -> Self {
        self.duplex_capacity = bytes.max(64);
        self
    }

    pub fn failpoints(&self) -> &Arc<Failpoints> {
        &self.failpoints
    }

    pub fn state(&self) -> &Arc<Mutex<SimAcpState>> {
        &self.state
    }

    /// Enqueues a scripted turn that will be consumed by the next `session/prompt` request.
    pub fn enqueue_turn(&self, turn: SimAcpScriptedTurn) {
        self.state.lock().unwrap().scripted_turns.push_back(turn);
    }

    /// Injects an unsolicited wire action into the live warm ACP agent stream for `session_id`
    /// (exercising real `tokio::io::duplex` + `AcpStdioClient` + `AppServer` persistent pump).
    pub fn inject_unsolicited_action(
        &self,
        session_id: &str,
        action: SimAcpUnsolicitedAction,
    ) -> Result<()> {
        let tx = self
            .state
            .lock()
            .unwrap()
            .unsolicited_senders
            .get(session_id)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!("no live SimAcpTransport stream for session '{session_id}'")
            })?;
        tx.send(action).map_err(|_| {
            anyhow::anyhow!("live SimAcpTransport stream closed for session '{session_id}'")
        })
    }

    /// Returns the most recently connected live ACP `session_id` on this transport.
    pub fn latest_live_session_id(&self) -> Option<String> {
        self.state.lock().unwrap().last_live_session_id.clone()
    }

    /// Marks all currently live connections and their already-emitted replies as tainted
    /// (called on simulated server crash, graceful stop, or host reboot so aborted/interrupted
    /// pre-crash wire chunks do not trip completeness checks, while future post-recovery turns
    /// on the same `provider_session_id` via `session/load` remain untainted and strictly checked).
    pub fn mark_live_sessions_tainted(&self) {
        let mut st = self.state.lock().unwrap();
        let active_conns: Vec<u64> = st.active_connections.iter().copied().collect();
        for cid in active_conns {
            st.tainted_connections.insert(cid);
        }
        let mut live_sids: std::collections::BTreeSet<String> =
            st.unsolicited_senders.keys().cloned().collect();
        for sid in st.active_session_by_conn.values() {
            live_sids.insert(sid.clone());
        }
        if let Some(last) = st.last_live_session_id.clone() {
            live_sids.insert(last);
        }
        for reply in &mut st.emitted_parent_replies {
            if live_sids.contains(&reply.session_id) {
                reply.tainted = true;
                reply.conn_crashed = true;
            }
        }
    }

    /// Returns all parent-session parts emitted on untainted turns (excluding replies from
    /// cancelled, EOF-aborted, or server-crashed turns/generations, while preserving untainted
    /// post-recovery turns on the same `provider_session_id`).
    pub fn untainted_emitted_parent_replies(&self) -> Vec<SimAcpEmittedReply> {
        let st = self.state.lock().unwrap();
        st.emitted_parent_replies
            .iter()
            .filter(|r| {
                !r.tainted
                    && (r.unsolicited
                        || !st
                            .tainted_turns
                            .contains(&(r.session_id.clone(), r.prompt_seq)))
            })
            .cloned()
            .collect()
    }

    /// Returns all in-flight pre-steer P1 chunks emitted right as a native steer arrived
    /// (covering both accepted steers AND rejected steers whose P1 was later cancelled by
    /// fallback), excluding only chunks from crashed/rebooted server connections.
    pub fn inflight_pre_steer_replies(&self) -> Vec<SimAcpEmittedReply> {
        let st = self.state.lock().unwrap();
        st.emitted_parent_replies
            .iter()
            .filter(|r| r.pre_steer_inflight && !r.conn_crashed)
            .cloned()
            .collect()
    }

    /// Returns all post-cancel trailing `session/update` emissions sent AFTER `session/prompt`
    /// settled with `stopReason: "cancelled"` (used to detect BUG-P3 ghost async messages).
    pub fn post_cancel_trailing_emissions(&self) -> Vec<SimAcpPostCancelTrailing> {
        self.state
            .lock()
            .unwrap()
            .post_cancel_trailing_emissions
            .clone()
    }

    /// When `true`, any ACP turn whose session `cwd` ends with `_merge_queue` automatically
    /// pauses on a permission request (unless a scripted turn already specifies one) until
    /// `session/cancel` or permission resolution.
    pub fn set_hold_merge_queue_turns(&self, hold: bool) {
        self.state.lock().unwrap().hold_merge_queue_turns = hold;
    }

    /// Returns a snapshot of a known session record by `session_id`.
    pub fn session_record(&self, session_id: &str) -> Option<SimAcpSessionRecord> {
        self.state.lock().unwrap().sessions.get(session_id).cloned()
    }

    /// Registers or replaces a simulated Codex child thread for on-demand transcript & control RPCs.
    pub fn register_codex_child_thread(&self, child: SimCodexChildThread) {
        self.state
            .lock()
            .unwrap()
            .codex_child_threads
            .insert(child.thread_id.clone(), child);
    }

    /// Returns a snapshot of a simulated Codex child thread by `thread_id`.
    pub fn codex_child_thread(&self, thread_id: &str) -> Option<SimCodexChildThread> {
        self.state
            .lock()
            .unwrap()
            .codex_child_threads
            .get(thread_id)
            .cloned()
    }

    /// Simulates an abrupt OS host reboot killing all live ACP child processes on this host.
    ///
    /// Clears in-flight `active_prompts_by_thread`, marks any non-terminal simulated Codex child
    /// threads (and their running turns) as `"interrupted"`, and applies `survival` to persisted
    /// ACP sessions (`Preserve` / `DropSessions` / `RejectLoadUnsupported`).
    pub fn on_host_reboot(&self, survival: AcpDiskSessionSurvival) {
        let mut st = self.state.lock().unwrap();
        st.active_prompts_by_thread.clear();
        for child in st.codex_child_threads.values_mut() {
            if !matches!(
                child.status.as_str(),
                "completed" | "failed" | "cancelled" | "interrupted"
            ) {
                child.status = "interrupted".to_owned();
            }
            for turn in &mut child.turns {
                if !matches!(
                    turn.status.as_str(),
                    "completed" | "failed" | "cancelled" | "interrupted"
                ) {
                    turn.status = "interrupted".to_owned();
                }
            }
        }
        match survival {
            AcpDiskSessionSurvival::Preserve => {
                st.reject_load_unsupported = false;
            }
            AcpDiskSessionSurvival::DropSessions => {
                st.sessions.clear();
                st.reject_load_unsupported = false;
            }
            AcpDiskSessionSurvival::RejectLoadUnsupported => {
                st.reject_load_unsupported = true;
            }
        }
    }

    /// Returns a snapshot of all recorded ACP wire prompt telemetry records in chronological order.
    pub fn prompt_telemetry(&self) -> Vec<SimAcpPromptTelemetry> {
        self.state.lock().unwrap().prompt_telemetry.clone()
    }

    /// Returns a snapshot of all recorded `turn/steer` telemetry records in chronological order.
    pub fn steer_telemetry(&self) -> Vec<SimAcpSteerTelemetry> {
        self.state.lock().unwrap().steer_telemetry.clone()
    }

    /// Returns peak observed concurrent `session/prompt` / `turn/start` executions per thread key.
    pub fn max_concurrent_prompts_by_thread(&self) -> BTreeMap<String, usize> {
        self.state
            .lock()
            .unwrap()
            .max_concurrent_prompts_by_thread
            .clone()
    }

    /// Total number of ACP/Codex child processes spawned by this transport.
    pub fn process_spawn_count(&self) -> usize {
        self.state.lock().unwrap().connections
    }

    /// Number of currently live simulated ACP/Codex child processes.
    pub fn active_processes(&self) -> usize {
        self.state.lock().unwrap().active_processes
    }

    /// High-water mark of concurrently running simulated ACP/Codex child processes.
    pub fn max_concurrent_processes(&self) -> usize {
        self.state.lock().unwrap().max_concurrent_processes
    }

    /// Total number of successful native root-thread steers handled (Codex `turn/steer` +
    /// `Agy` concurrent `session/prompt` baton-handoff).
    pub fn native_steer_count(&self) -> usize {
        self.state.lock().unwrap().native_steer_count
    }

    /// Total number of successful `Agy` concurrent `session/prompt` baton-handoff steers handled.
    pub fn prompt_steer_count(&self) -> usize {
        self.state.lock().unwrap().prompt_steer_count
    }

    /// Total number of `session/cancel` notifications received across all sessions on this transport.
    pub fn cancel_count(&self) -> usize {
        self.state.lock().unwrap().received_cancels.len()
    }

    /// Number of `session/cancel` notifications received for a specific `provider_session_id`.
    pub fn cancel_count_for_session(&self, session_id: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .received_cancels
            .iter()
            .filter(|s| s.as_str() == session_id)
            .count()
    }

    /// Configures a virtual-clock delay during ACP `initialize` and `session/new` handshakes
    /// so deterministic tests can inject mid-handshake `chat.cancel` / `chat.steer` races.
    pub fn set_handshake_delay_ms(&self, delay_ms: u64) {
        self.state.lock().unwrap().handshake_delay_ms = delay_ms;
    }

    /// Overrides the dynamic model list advertised by `session/new` (ACP) and `model/list`
    /// (Codex app-server). Pass `None` to restore the default simulated model catalog.
    pub fn set_available_models(&self, models: Option<Vec<Value>>) {
        self.state.lock().unwrap().available_models = models;
    }

    /// Configures page size for cursor-paginated Codex `model/list` responses (`nextCursor`).
    pub fn set_codex_model_list_page_size(&self, page_size: Option<usize>) {
        self.state.lock().unwrap().codex_model_list_page_size = page_size;
    }

    /// Configures optional default `model` and `reasoningEffort` returned by Codex `thread/start`.
    pub fn set_codex_thread_start_defaults(
        &self,
        model: Option<String>,
        reasoning_effort: Option<String>,
    ) {
        self.state.lock().unwrap().codex_thread_start_defaults =
            if model.is_some() || reasoning_effort.is_some() {
                Some((model, reasoning_effort))
            } else {
                None
            };
    }

    /// Aggregates all recorded ACP wire prompt telemetry into a compact summary.
    pub fn prompt_telemetry_summary(&self) -> SimAcpPayloadSummary {
        let st = self.state.lock().unwrap();
        let mut summary = SimAcpPayloadSummary::default();
        for rec in &st.prompt_telemetry {
            summary.record(rec);
        }
        summary
    }

    /// Connects a fresh [`AcpStdioClient<DuplexStream, DuplexStream>`] directly (concrete type).
    pub fn connect_duplex(&self, config: &AcpLaunchConfig) -> Arc<dyn StructuredSession> {
        {
            let mut st = self.state.lock().unwrap();
            st.connections += 1;
            st.launched_configs.push(config.clone());
        }
        let (client_rx, agent_tx) = tokio::io::duplex(self.duplex_capacity);
        let (agent_rx, client_tx) = tokio::io::duplex(self.duplex_capacity);

        let agent_task = tokio::spawn(self.clone().run_acp_agent(
            agent_rx,
            agent_tx,
            config.backend,
        ));

        Arc::new(SimSpawnedSession::new(
            AcpStdioClient::new_for_backend(client_rx, client_tx, config.backend),
            agent_task,
        ))
    }

    /// Connects a fresh [`CodexAppServerSession<DuplexStream, DuplexStream>`] speaking native
    /// `codex app-server` JSON-RPC 2.0 over `tokio::io::duplex`.
    pub fn connect_codex_duplex(&self, config: &AcpLaunchConfig) -> Arc<dyn StructuredSession> {
        {
            let mut st = self.state.lock().unwrap();
            st.connections += 1;
            st.launched_configs.push(config.clone());
        }
        let (client_rx, agent_tx) = tokio::io::duplex(self.duplex_capacity);
        let (agent_rx, client_tx) = tokio::io::duplex(self.duplex_capacity);

        let agent_task = tokio::spawn(self.clone().run_codex_app_server_agent(agent_rx, agent_tx));

        Arc::new(SimSpawnedSession::new(
            CodexAppServerSession::new(client_rx, client_tx),
            agent_task,
        ))
    }
}

/// Simulated spawned child process wrapper around a wire-level [`StructuredSession`] client.
/// Mirrors `SpawnedAcpSession` (`kill_on_drop(true)` + async `kill()`) by aborting and awaiting
/// the simulated agent task so evicted/timed-out processes immediately drop their
/// [`ActivePromptGuard`] and [`ActiveProcessGuard`].
struct SimSpawnedSession<S> {
    inner: S,
    agent_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl<S> SimSpawnedSession<S> {
    fn new(inner: S, agent_task: tokio::task::JoinHandle<()>) -> Self {
        Self {
            inner,
            agent_task: tokio::sync::Mutex::new(Some(agent_task)),
        }
    }
}

impl<S> Drop for SimSpawnedSession<S> {
    fn drop(&mut self) {
        if let Some(handle) = self.agent_task.get_mut().take() {
            handle.abort();
        }
    }
}

impl<S: StructuredSession + 'static> StructuredSession for SimSpawnedSession<S> {
    fn initialize(
        &self,
        params: canban_acp::AcpInitializeParams,
    ) -> BoxFuture<'_, Result<canban_acp::AcpInitializeResult>> {
        self.inner.initialize(params)
    }

    fn session_new(
        &self,
        params: canban_acp::AcpSessionNewParams,
    ) -> BoxFuture<'_, Result<canban_acp::AcpSessionNewResult>> {
        self.inner.session_new(params)
    }

    fn session_load(
        &self,
        params: canban_acp::AcpSessionLoadParams,
    ) -> BoxFuture<'_, Result<canban_acp::AcpSessionLoadResult>> {
        self.inner.session_load(params)
    }

    fn session_prompt(
        &self,
        params: canban_acp::AcpSessionPromptParams,
    ) -> BoxFuture<'_, Result<canban_acp::AcpSessionPromptResult>> {
        self.inner.session_prompt(params)
    }

    fn session_cancel(
        &self,
        params: canban_acp::AcpSessionCancelParams,
    ) -> BoxFuture<'_, Result<()>> {
        self.inner.session_cancel(params)
    }

    fn supports_native_steer(&self) -> bool {
        self.inner.supports_native_steer()
    }

    fn session_steer(
        &self,
        params: canban_acp::AcpSessionSteerParams,
    ) -> BoxFuture<'_, Result<canban_acp::AcpSessionSteerResult>> {
        self.inner.session_steer(params)
    }

    fn session_set_model(
        &self,
        params: canban_acp::AcpSessionSetModelParams,
    ) -> BoxFuture<'_, Result<()>> {
        self.inner.session_set_model(params)
    }

    fn session_set_mode(
        &self,
        params: canban_acp::AcpSessionSetModeParams,
    ) -> BoxFuture<'_, Result<()>> {
        self.inner.session_set_mode(params)
    }

    fn set_reasoning_effort(&self, effort: Option<String>) -> BoxFuture<'_, Result<()>> {
        self.inner.set_reasoning_effort(effort)
    }

    fn respond_permission(
        &self,
        request_id: AcpJsonRpcId,
        response: AcpPermissionResponse,
    ) -> BoxFuture<'_, Result<()>> {
        self.inner.respond_permission(request_id, response)
    }

    fn next_event(&self) -> BoxFuture<'_, Option<canban_acp::AcpEvent>> {
        self.inner.next_event()
    }

    fn try_next_event(&self) -> Option<canban_acp::AcpEvent> {
        self.inner.try_next_event()
    }

    fn fetch_child_transcript(
        &self,
        child_session_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> BoxFuture<'_, Result<canban_acp::ChildTranscriptPage>> {
        self.inner
            .fetch_child_transcript(child_session_id, cursor, limit)
    }

    fn control_child(
        &self,
        child_session_id: &str,
        action: canban_acp::AgentRunControlAction,
    ) -> BoxFuture<'_, Result<Value>> {
        self.inner.control_child(child_session_id, action)
    }

    fn control_child_with_meta(
        &self,
        child_session_id: &str,
        action: canban_acp::AgentRunControlAction,
        meta: Option<Value>,
    ) -> BoxFuture<'_, Result<Value>> {
        self.inner
            .control_child_with_meta(child_session_id, action, meta)
    }

    fn kill(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let handle = self.agent_task.lock().await.take();
            if let Some(handle) = handle {
                handle.abort();
                let _ = handle.await;
            }
            Ok(())
        })
    }
}

pub(super) struct AbortTaskGuard(pub(super) tokio::task::JoinHandle<()>);

impl AbortTaskGuard {
    pub(super) fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for AbortTaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl AgentTransport for SimAcpTransport {
    fn backend_name(&self) -> &str {
        &self.backend_name
    }

    fn connect(
        &self,
        config: &AcpLaunchConfig,
    ) -> BoxFuture<'_, Result<Arc<dyn StructuredSession>>> {
        let backend_fp = format!("{FP_ACP_EOF_ON_CONNECT}.{}", config.backend.as_str());
        if self.failpoints.check(FP_ACP_EOF_ON_CONNECT).is_err()
            || self.failpoints.check(&backend_fp).is_err()
        {
            return Box::pin(async { anyhow::bail!("simulated ACP process crash during connect") });
        }
        if config.uses_codex_app_server() {
            let session = self.connect_codex_duplex(config);
            Box::pin(async move { Ok(session) })
        } else {
            let client = self.connect_duplex(config);
            Box::pin(async move { Ok(client) })
        }
    }
}

pub(super) async fn write_wire_bytes(
    writer: &mut DuplexStream,
    bytes: &[u8],
    chunk_bytes: Option<usize>,
) -> Result<()> {
    if let Some(step) = chunk_bytes.filter(|&n| n > 0 && n < bytes.len()) {
        for slice in bytes.chunks(step) {
            writer.write_all(slice).await?;
            writer.flush().await?;
            tokio::task::yield_now().await;
        }
    } else {
        writer.write_all(bytes).await?;
        writer.flush().await?;
    }
    Ok(())
}

pub(super) async fn write_json_line(
    writer: &mut DuplexStream,
    payload: &Value,
    chunk_bytes: Option<usize>,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    write_wire_bytes(writer, &bytes, chunk_bytes).await
}

pub(super) fn active_chunk_bytes(
    failpoints: &Failpoints,
    scripted: Option<usize>,
) -> Option<usize> {
    if scripted.is_some() {
        return scripted;
    }
    if failpoints.check(FP_ACP_PARTIAL_CHUNKS).is_err() {
        Some(DEFAULT_PARTIAL_CHUNK_BYTES)
    } else {
        None
    }
}

pub(super) struct ActiveProcessGuard {
    state: Arc<Mutex<SimAcpState>>,
    pub(super) connection_id: u64,
}

impl ActiveProcessGuard {
    pub(super) fn enter(state: Arc<Mutex<SimAcpState>>) -> Self {
        let connection_id = {
            let mut st = state.lock().unwrap();
            st.next_connection_id += 1;
            let cid = st.next_connection_id;
            st.active_connections.insert(cid);
            st.active_processes += 1;
            if st.active_processes > st.max_concurrent_processes {
                st.max_concurrent_processes = st.active_processes;
            }
            cid
        };
        Self {
            state,
            connection_id,
        }
    }
}

impl Drop for ActiveProcessGuard {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.active_processes = st.active_processes.saturating_sub(1);
        st.active_connections.remove(&self.connection_id);
        st.active_session_by_conn.remove(&self.connection_id);
    }
}

/// Builds a Claude-style mid-child `session/request_permission` payload correlated via
/// `_meta.claudeCode.parentToolUseId`.
pub fn claude_mid_child_permission_spec(parent_tool_use_id: &str) -> SimAcpPermissionSpec {
    SimAcpPermissionSpec {
        tool_call: json!({
            "toolCallId": format!("tc-perm-{parent_tool_use_id}"),
            "title": "Bash",
            "kind": "execute",
            "rawInput": { "command": "cargo check -p canban-acp" },
            "_meta": {
                "claudeCode": {
                    "parentToolUseId": parent_tool_use_id,
                    "toolName": "Bash",
                }
            }
        }),
        ..SimAcpPermissionSpec::default()
    }
}

/// Builds a wire-faithful Claude Code (`claude-agent-acp`) turn exercising:
/// - Depth-1 `Agent` subagent spawn with `subagent_type`, `model`, `description`, `prompt`
/// - Child tool call correlated via `_meta.claudeCode.parentToolUseId` + `_meta.claudeCode.toolName`
/// - Depth-2 nested `Task` subagent correlated under depth-1 via `_meta.claudeCode.parentToolUseId`
/// - Depth-2 child tool call correlated under depth-2
/// - Optional mid-child permission request correlated via `_meta.claudeCode.parentToolUseId`
/// - Terminal completion returning `agent_id` for subsequent resume aliasing.
pub fn claude_nested_subagent_turn(
    tag: &str,
    agent_id: &str,
    with_mid_child_permission: bool,
) -> SimAcpScriptedTurn {
    let p1 = format!("toolu_claude_p1_{tag}");
    let c1 = format!("toolu_claude_c1_{tag}");
    let p2 = format!("toolu_claude_p2_{tag}");
    let c2 = format!("toolu_claude_c2_{tag}");
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": p1,
                "title": "Agent",
                "kind": "other",
                "status": "running",
                "rawInput": {
                    "subagent_type": "Explore",
                    "description": format!("Audit ACP wire normalization ({tag})"),
                    "prompt": "Inspect crates/acp/src/normalize.rs and check child correlation",
                    "model": "claude-sonnet-4-5",
                },
                "_meta": {
                    "claudeCode": {
                        "toolName": "Agent",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": c1,
                "title": "Read",
                "kind": "read",
                "status": "running",
                "rawInput": { "file_path": "crates/acp/src/normalize.rs" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": p1,
                        "toolName": "Read",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": c1,
                "status": "completed",
                "rawOutput": { "summary": "Read 635 lines of normalize.rs" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": p1,
                        "toolName": "Read",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": p2,
                "title": "Task",
                "kind": "other",
                "status": "running",
                "rawInput": {
                    "subagent_type": "verifier",
                    "description": format!("Verify depth-2 permission correlation ({tag})"),
                    "model": "claude-haiku-4-5",
                },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": p1,
                        "toolName": "Task",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": c2,
                "title": "Grep",
                "kind": "search",
                "status": "running",
                "rawInput": { "pattern": "parentToolUseId" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": p2,
                        "toolName": "Grep",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": c2,
                "status": "completed",
                "rawOutput": { "summary": "Matched 4 correlation sites" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": p2,
                        "toolName": "Grep",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": p2,
                "status": "completed",
                "rawOutput": { "summary": "Depth-2 verification passed" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": p1,
                        "toolName": "Task",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": p1,
                "status": "completed",
                "rawOutput": {
                    "summary": format!("Claude audit complete ({tag})"),
                    "agent_id": agent_id,
                },
                "_meta": {
                    "claudeCode": {
                        "toolName": "Agent",
                        "agentId": agent_id,
                    }
                }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("Claude nested subagent finished ({tag}).") }
            }),
        ],
        permission_request: with_mid_child_permission
            .then(|| claude_mid_child_permission_spec(&p1)),
        ..SimAcpScriptedTurn::default()
    }
}

/// Builds a wire-faithful Claude Code resumed subagent turn using `rawInput.resume = agent_id`
/// under a fresh `toolCallId`, plus a correlated child step and completion.
pub fn claude_resume_subagent_turn(tag: &str, agent_id: &str) -> SimAcpScriptedTurn {
    let resume_call = format!("toolu_claude_resume_{tag}");
    let step_call = format!("toolu_claude_resume_step_{tag}");
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": resume_call,
                "title": "Agent",
                "kind": "other",
                "status": "running",
                "rawInput": {
                    "resume": agent_id,
                    "description": format!("Follow-up verification ({tag})"),
                    "prompt": "Check edge cases on resumed session",
                },
                "_meta": {
                    "claudeCode": {
                        "toolName": "Agent",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": step_call,
                "title": "Bash",
                "kind": "execute",
                "status": "running",
                "rawInput": { "command": "git diff --stat" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": resume_call,
                        "toolName": "Bash",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": step_call,
                "status": "completed",
                "rawOutput": { "summary": "Working tree clean" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": resume_call,
                        "toolName": "Bash",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": resume_call,
                "status": "completed",
                "rawOutput": {
                    "summary": format!("Resumed follow-up complete ({tag})"),
                    "agent_id": agent_id,
                },
                "_meta": {
                    "claudeCode": {
                        "toolName": "Agent",
                        "agentId": agent_id,
                    }
                }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("Resumed Claude agent {agent_id} cleanly.") }
            }),
        ],
        ..SimAcpScriptedTurn::default()
    }
}

/// Builds a wire-faithful Claude Code experimental Agent Teams turn exercising
/// `TeamCreate`, `TeammateTool` (with correlated child step via `parentToolUseId`),
/// `TaskCreate`, `SendMessage`, `TaskUpdate`, and `TeamDelete`.
pub fn claude_teams_turn(tag: &str) -> SimAcpScriptedTurn {
    let team = format!("claude-team-{tag}");
    let tm_call = format!("toolu_teammate_{tag}");
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("toolu_team_create_{tag}"),
                "title": "TeamCreate",
                "kind": "other",
                "status": "completed",
                "rawInput": {
                    "team_name": team,
                    "description": format!("Auth Hardening Team ({tag})"),
                },
                "_meta": { "claudeCode": { "toolName": "TeamCreate", "teamName": team } }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": tm_call,
                "title": "TeammateTool",
                "kind": "other",
                "status": "running",
                "rawInput": {
                    "operation": "spawn",
                    "team_name": team,
                    "name": "auditor",
                    "subagent_type": "security-reviewer",
                    "model": "claude-opus-4-6",
                    "prompt": "Review token validation",
                },
                "_meta": { "claudeCode": { "toolName": "TeammateTool", "teamName": team } }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("toolu_tm_step_{tag}"),
                "title": "Read",
                "kind": "read",
                "status": "completed",
                "rawInput": { "file_path": "crates/acp/src/normalize_acp_v1.rs" },
                "_meta": {
                    "claudeCode": {
                        "parentToolUseId": tm_call,
                        "toolName": "Read",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("toolu_task_create_{tag}"),
                "title": "TaskCreate",
                "kind": "other",
                "status": "completed",
                "rawInput": {
                    "taskId": "task-1",
                    "subject": "Verify permission correlation",
                    "status": "in_progress",
                    "owner": "auditor",
                },
                "_meta": { "claudeCode": { "toolName": "TaskCreate" } }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("toolu_send_msg_{tag}_1"),
                "title": "SendMessage",
                "kind": "other",
                "status": "completed",
                "rawInput": {
                    "team_name": team,
                    "from": "team-lead",
                    "recipient": "auditor",
                    "type": "message",
                    "content": format!("@auditor please verify permission gating for {tag}"),
                    "seq": 1,
                },
                "_meta": { "claudeCode": { "toolName": "SendMessage", "teamName": team } }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("toolu_task_update_{tag}"),
                "title": "TaskUpdate",
                "kind": "other",
                "status": "completed",
                "rawInput": {
                    "taskId": "task-1",
                    "status": "completed",
                },
                "_meta": { "claudeCode": { "toolName": "TaskUpdate" } }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": tm_call,
                "title": "TeammateTool",
                "kind": "other",
                "status": "completed",
                "rawInput": {
                    "operation": "spawn",
                    "team_name": team,
                    "name": "auditor",
                    "subagent_type": "security-reviewer",
                },
                "rawOutput": { "summary": "Security checks passed" },
                "_meta": { "claudeCode": { "toolName": "TeammateTool", "teamName": team } }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("toolu_team_delete_{tag}"),
                "title": "TeamDelete",
                "kind": "other",
                "status": "completed",
                "rawInput": { "team_name": team },
                "_meta": { "claudeCode": { "toolName": "TeamDelete", "teamName": team } }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("Claude Agent Team {team} completed.") }
            }),
        ],
        ..SimAcpScriptedTurn::default()
    }
}

/// Builds a wire-faithful OpenCode (`opencode acp`) `task` turn returning child `sessionID`
/// in metadata/output while degrading cleanly to `SubagentVisibilityTier::Coarse` when child
/// session events are absent.
pub fn opencode_task_turn(tag: &str, child_session_id: &str) -> SimAcpScriptedTurn {
    let call_id = format!("oc_task_{tag}");
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call_id,
                "title": "task",
                "kind": "other",
                "status": "running",
                "rawInput": {
                    "subagent_type": "explore",
                    "description": format!("OpenCode repository scan ({tag})"),
                    "prompt": "Find all RPC endpoints in crates/app-server",
                },
                "metadata": {
                    "sessionID": child_session_id,
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "status": "completed",
                "rawOutput": {
                    "sessionID": child_session_id,
                    "summary": format!("Indexed 42 RPC handlers ({tag})"),
                },
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("OpenCode task completed ({child_session_id}).") }
            }),
        ],
        ..SimAcpScriptedTurn::default()
    }
}

/// Builds a wire-faithful Gemini CLI (`gemini --acp`) coarse subagent turn (`Codebase Investigator`
/// + `kind == "subagent"`) that yields `SubagentVisibilityTier::Coarse` and `has_transcript = false`.
pub fn gemini_coarse_subagent_turn(tag: &str) -> SimAcpScriptedTurn {
    let call_id = format!("gem_sub_{tag}");
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call_id,
                "title": "Codebase Investigator",
                "kind": "subagent",
                "status": "running",
                "rawInput": {
                    "objective": format!("Map SQLite schema migrations ({tag})"),
                    "model": "gemini-2.5-pro",
                },
                "_meta": {
                    "geminiCli": {
                        "isSubagent": true,
                        "agentName": "Codebase Investigator",
                        "model": "gemini-2.5-pro",
                    }
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "status": "completed",
                "rawOutput": {
                    "text": format!("session_id: not-a-transcript-id\nMapped 35 schema migrations cleanly ({tag})"),
                    "summary": format!("Mapped 35 schema migrations cleanly ({tag})"),
                }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("Gemini investigation finished ({tag}).") }
            }),
        ],
        ..SimAcpScriptedTurn::default()
    }
}

/// Builds a wire-faithful `pi` (`pi-acp`) turn emitting normal MCP tools named `"task"`,
/// `"agent"`, `"invoke_subagent"`, `"TeamCreate"`, `"SendMessage"`, `"Codebase Investigator"`,
/// and even a `kind == "subagent"` frame to verify strict unconditional negative-gating
/// (0 `AgentRun`s, 0 `SwarmGroup`s, 0 `ChatContentPart::Subagent`, kept as `ChatContentPart::ToolCall`).
pub fn pi_normal_task_tool_turn(tag: &str) -> SimAcpScriptedTurn {
    let t1 = format!("pi_mcp_task_{tag}");
    let t2 = format!("pi_mcp_agent_{tag}");
    let t3 = format!("pi_mcp_invoke_{tag}");
    let t4 = format!("pi_mcp_team_{tag}");
    let t5 = format!("pi_mcp_send_{tag}");
    let t6 = format!("pi_mcp_gem_{tag}");
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": t1,
                "title": "task",
                "name": "task",
                "kind": "other",
                "status": "running",
                "rawInput": {
                    "action": "create",
                    "description": format!("Normal MCP task item ({tag})"),
                }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": t1,
                "status": "completed",
                "rawOutput": {
                    "ok": true,
                    "sessionID": "not-a-subagent-session",
                    "summary": "Created todo task #7",
                }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": t2,
                "title": "agent",
                "name": "agent",
                "kind": "execute",
                "status": "completed",
                "rawInput": { "query": "status" },
                "rawOutput": { "text": "Normal pi tool output" }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": t3,
                "title": "invoke_subagent",
                "kind": "subagent",
                "status": "completed",
                "rawInput": { "role": "noop" }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": t4,
                "title": "TeamCreate",
                "kind": "other",
                "status": "completed",
                "rawInput": { "team_name": "should-not-create" }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": t5,
                "title": "SendMessage",
                "kind": "other",
                "status": "completed",
                "rawInput": { "team_name": "should-not-create", "content": "noop" }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": t6,
                "title": "Codebase Investigator",
                "kind": "other",
                "status": "completed",
                "rawInput": { "objective": "noop" }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("Pi completed normal MCP task tool ({tag}).") }
            }),
        ],
        ..SimAcpScriptedTurn::default()
    }
}

/// Builds a wire-faithful `pi` (`pi-acp`) ACP v1 rich turn emitting:
/// - `agent_thought_chunk` (coalesced thinking),
/// - `tool_call` (`in_progress`),
/// - `tool_call_update` (`completed` with standard ACP v1 `content` text + diff and NO `rawOutput`,
///   exposing BUG-P2),
/// - follow-up partial `tool_call_update` omitting `status` (only `locations`, exposing BUG-P1),
/// - `usage_update` + `plan` + `available_commands_update`,
/// - final `agent_message_chunk`.
pub fn pi_rich_acp_v1_turn(tag: &str) -> SimAcpScriptedTurn {
    let call_id = format!("pi_acp_v1_tool_{tag}");
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": format!("Pi thinking through {tag}.") }
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call_id,
                "title": "edit_file",
                "name": "edit_file",
                "kind": "edit",
                "status": "in_progress",
                "rawInput": { "path": "src/lib.rs" }
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "status": "completed",
                "content": [
                    {
                        "type": "content",
                        "content": {
                            "type": "text",
                            "text": format!("Pi ACP v1 tool output ({tag})")
                        }
                    },
                    {
                        "type": "diff",
                        "path": "src/lib.rs",
                        "oldText": "let x = 1;",
                        "newText": format!("let x = 2; // {tag}")
                    }
                ]
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "locations": [{ "path": "src/lib.rs", "line": 42 }]
            }),
            json!({
                "sessionUpdate": "usage_update",
                "usage": { "inputTokens": 64, "outputTokens": 28 }
            }),
            json!({
                "sessionUpdate": "plan",
                "entries": [
                    { "content": format!("Verify Pi ACP v1 turn {tag}"), "status": "completed" }
                ]
            }),
            json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    { "name": "plan", "description": "Create a step-by-step plan", "kind": "command" },
                    { "name": "compact", "description": "Compact context", "kind": "command" }
                ]
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("Pi rich ACP v1 reply ({tag}).") }
            }),
        ],
        ..SimAcpScriptedTurn::default()
    }
}

/// Extracts `_meta.canban = { thread_id, trigger_message_id, client_request_key }` from an ACP or
/// Codex prompt/steer request payload.
pub(super) fn extract_canban_meta(
    params: &Value,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(canban) = params.get("_meta").and_then(|m| m.get("canban")) else {
        return (None, None, None);
    };
    let field = |name: &str| {
        canban
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    (
        field("thread_id"),
        field("trigger_message_id"),
        field("client_request_key"),
    )
}

/// RAII concurrency guard tracking simultaneous in-flight `session/prompt` / `turn/start`
/// executions per thread key on [`SimAcpTransport`].
pub(super) struct ActivePromptGuard {
    state: Arc<Mutex<SimAcpState>>,
    key: String,
}

impl ActivePromptGuard {
    pub(super) fn enter(state: Arc<Mutex<SimAcpState>>, key: String) -> Self {
        {
            let mut st = state.lock().unwrap();
            let active = st.active_prompts_by_thread.entry(key.clone()).or_insert(0);
            *active += 1;
            let current = *active;
            let peak = st
                .max_concurrent_prompts_by_thread
                .entry(key.clone())
                .or_insert(0);
            if current > *peak {
                *peak = current;
            }
        }
        Self { state, key }
    }
}

impl Drop for ActivePromptGuard {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap();
        if let Some(active) = st.active_prompts_by_thread.get_mut(&self.key) {
            *active = active.saturating_sub(1);
        }
    }
}
