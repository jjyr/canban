//! Wire-level deterministic ACP agent fake driving real [`canban_acp::AcpStdioClient`]
//! over `tokio::io::duplex`.
//!
//! Because both production subprocesses and `SimAcpTransport` run through `AcpStdioClient`,
//! DST exercises the exact same newline-delimited JSON-RPC 2.0 wire parser, partial-line
//! buffer, request/response correlator, interleaved `session/update` + `session/request_permission`
//! router, `session/cancel` race handling, malformed-line recovery, and mid-stream EOF handling.
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use canban_acp::{
    ACP_PROTOCOL_VERSION, AcpBackendKind, AcpJsonRpcId, AcpLaunchConfig, AcpMcpServerConfig,
    AcpMcpServerEnv, AcpPermissionOption, AcpPermissionOutcome, AcpPermissionResponse,
    AcpStdioClient, AgentTransport, BoxFuture, CodexAppServerSession, JSONRPC_VERSION,
    StructuredSession,
};
use canban_types::{Clock, Failpoints, IdGen};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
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
    pub fn connect_duplex(
        &self,
        config: &AcpLaunchConfig,
    ) -> Arc<AcpStdioClient<DuplexStream, DuplexStream>> {
        {
            let mut st = self.state.lock().unwrap();
            st.connections += 1;
            st.launched_configs.push(config.clone());
        }
        let (client_rx, agent_tx) = tokio::io::duplex(self.duplex_capacity);
        let (agent_rx, client_tx) = tokio::io::duplex(self.duplex_capacity);

        tokio::spawn(
            self.clone()
                .run_acp_agent(agent_rx, agent_tx, config.backend),
        );

        Arc::new(AcpStdioClient::new_for_backend(
            client_rx,
            client_tx,
            config.backend,
        ))
    }

    /// Connects a fresh [`CodexAppServerSession<DuplexStream, DuplexStream>`] speaking native
    /// `codex app-server` JSON-RPC 2.0 over `tokio::io::duplex`.
    pub fn connect_codex_duplex(
        &self,
        config: &AcpLaunchConfig,
    ) -> Arc<CodexAppServerSession<DuplexStream, DuplexStream>> {
        {
            let mut st = self.state.lock().unwrap();
            st.connections += 1;
            st.launched_configs.push(config.clone());
        }
        let (client_rx, agent_tx) = tokio::io::duplex(self.duplex_capacity);
        let (agent_rx, client_tx) = tokio::io::duplex(self.duplex_capacity);

        tokio::spawn(self.clone().run_codex_app_server_agent(agent_rx, agent_tx));

        Arc::new(CodexAppServerSession::new(client_rx, client_tx))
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
            Box::pin(async move { Ok(session as Arc<dyn StructuredSession>) })
        } else {
            let client = self.connect_duplex(config);
            Box::pin(async move { Ok(client as Arc<dyn StructuredSession>) })
        }
    }
}

async fn write_wire_bytes(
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

async fn write_json_line(
    writer: &mut DuplexStream,
    payload: &Value,
    chunk_bytes: Option<usize>,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    write_wire_bytes(writer, &bytes, chunk_bytes).await
}

fn active_chunk_bytes(failpoints: &Failpoints, scripted: Option<usize>) -> Option<usize> {
    if scripted.is_some() {
        return scripted;
    }
    if failpoints.check(FP_ACP_PARTIAL_CHUNKS).is_err() {
        Some(DEFAULT_PARTIAL_CHUNK_BYTES)
    } else {
        None
    }
}

struct ActiveProcessGuard {
    state: Arc<Mutex<SimAcpState>>,
    connection_id: u64,
}

impl ActiveProcessGuard {
    fn enter(state: Arc<Mutex<SimAcpState>>) -> Self {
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

impl SimAcpTransport {
    async fn run_acp_agent(
        self,
        agent_rx: DuplexStream,
        mut agent_tx: DuplexStream,
        backend_kind: AcpBackendKind,
    ) {
        let proc_guard = ActiveProcessGuard::enter(Arc::clone(&self.state));
        let connection_id = proc_guard.connection_id;
        let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<Value>();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(agent_rx);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                            && inbound_tx.send(val).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        let (unsolicited_tx, mut unsolicited_rx) =
            mpsc::unbounded_channel::<SimAcpUnsolicitedAction>();
        let mut current_session_id: Option<String> = None;
        let mut pending_idle_permissions: BTreeMap<AcpJsonRpcId, Vec<Value>> = BTreeMap::new();

        loop {
            let msg = tokio::select! {
                biased;
                maybe_msg = inbound_rx.recv() => {
                    let Some(msg) = maybe_msg else {
                        break;
                    };
                    msg
                }
                Some(action) = unsolicited_rx.recv() => {
                    let Some(sid) = current_session_id.clone() else {
                        continue;
                    };
                    let chunk = active_chunk_bytes(&self.failpoints, None);
                    match action {
                        SimAcpUnsolicitedAction::SessionUpdate(update) => {
                            let note = build_session_update_note(&sid, &update);
                            if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                let mut st = self.state.lock().unwrap();
                                st.tainted_connections.insert(connection_id);
                                st.taint_unsolicited_for_session(&sid);
                                break;
                            }
                            if let Some((kind, text, tool_call_id)) =
                                extract_parent_emitted_part(backend_kind, &sid, &update)
                            {
                                let expected_tool_status =
                                    (kind == SimAcpEmittedPartKind::ToolCall)
                                        .then(|| extract_tool_status(&update))
                                        .flatten();
                                let expected_tool_output_markers =
                                    if kind == SimAcpEmittedPartKind::ToolCall {
                                        extract_tool_output_markers(&update)
                                    } else {
                                        Vec::new()
                                    };
                                let mut st = self.state.lock().unwrap();
                                let tainted = st.tainted_connections.contains(&connection_id);
                                let prompt_seq = st.session_prompt_seq.get(&sid).copied().unwrap_or(0);
                                st.emitted_parent_replies.push(SimAcpEmittedReply {
                                    session_id: sid,
                                    thread_id: None,
                                    trigger_message_id: None,
                                    client_request_key: None,
                                    prompt_seq,
                                    is_steer_reply: false,
                                    emitted_at_ms: self.clock.now_ms(),
                                    kind,
                                    text,
                                    tool_call_id,
                                    expected_tool_status,
                                    expected_tool_output_markers,
                                    pre_steer_inflight: false,
                                    steer_trigger_message_id: None,
                                    steer_client_request_key: None,
                                    unsolicited: true,
                                    tainted,
                                    conn_crashed: tainted,
                                });
                            }
                        }
                        SimAcpUnsolicitedAction::PermissionRequest {
                            spec,
                            after_response_updates,
                        } => {
                            let perm_id = AcpJsonRpcId::String(format!(
                                "sim-idle-perm-{}",
                                self.id_gen.next_id()
                            ));
                            let mut perm_params = json!({
                                "sessionId": sid,
                                "toolCall": spec.tool_call,
                                "options": spec.options,
                            });
                            if let Some(meta) = spec.tool_call.get("_meta").cloned() {
                                perm_params["_meta"] = meta;
                            }
                            let perm_req = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": perm_id,
                                "method": "session/request_permission",
                                "params": perm_params,
                            });
                            if write_json_line(&mut agent_tx, &perm_req, chunk).await.is_err() {
                                break;
                            }
                            pending_idle_permissions.insert(perm_id, after_response_updates);
                        }
                        SimAcpUnsolicitedAction::MalformedLine(line) => {
                            let mut bytes = line.into_bytes();
                            if !bytes.ends_with(b"\n") {
                                bytes.push(b'\n');
                            }
                            if write_wire_bytes(&mut agent_tx, &bytes, chunk).await.is_err() {
                                break;
                            }
                        }
                        SimAcpUnsolicitedAction::CloseStream => {
                            let mut st = self.state.lock().unwrap();
                            st.tainted_connections.insert(connection_id);
                            st.taint_unsolicited_for_session(&sid);
                            break;
                        }
                    }
                    continue;
                }
            };

            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                // Standalone response outside an active prompt turn: record if permission reply,
                // and emit any scripted post-approval updates for an idle permission request.
                if let Some((resp_id, outcome)) =
                    record_inbound_permission_response(&msg, &self.state)
                    && let Some(follow_ups) = pending_idle_permissions.remove(&resp_id)
                    && !matches!(outcome.outcome, AcpPermissionOutcome::Cancelled)
                    && let Some(sid) = current_session_id.as_deref()
                {
                    let chunk = active_chunk_bytes(&self.failpoints, None);
                    for update in follow_ups {
                        let note = build_session_update_note(sid, &update);
                        if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                            reader_task.abort();
                            if let Some(ref cur_sid) = current_session_id {
                                self.state
                                    .lock()
                                    .unwrap()
                                    .unsolicited_senders
                                    .remove(cur_sid);
                            }
                            return;
                        }
                    }
                }
                continue;
            };
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            self.state
                .lock()
                .unwrap()
                .received_requests
                .push((method.to_owned(), params.clone()));

            match method {
                "initialize" => {
                    if self.failpoints.check(FP_ACP_EOF_ON_INITIALIZE).is_err() {
                        break;
                    }
                    if let Some(req_id) = id {
                        let hs_delay = self.state.lock().unwrap().handshake_delay_ms;
                        if hs_delay > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(hs_delay)).await;
                        }
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "protocolVersion": ACP_PROTOCOL_VERSION,
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "promptCapabilities": { "image": true },
                                },
                                "agentInfo": {
                                    "name": self.backend_name,
                                    "version": "sim-1.0",
                                },
                                "authMethods": [],
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "session/new" => {
                    if let Some(req_id) = id {
                        let hs_delay = self.state.lock().unwrap().handshake_delay_ms;
                        if hs_delay > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(hs_delay)).await;
                        }
                        let session_id = format!("sim-acp-{}", self.id_gen.next_id());
                        let cwd = params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let mcp_servers: Vec<AcpMcpServerConfig> = params
                            .get("mcpServers")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        let meta = params.get("_meta").cloned();
                        let now_ms = self.clock.now_ms();
                        {
                            let mut st = self.state.lock().unwrap();
                            st.sessions.insert(
                                session_id.clone(),
                                SimAcpSessionRecord {
                                    session_id: session_id.clone(),
                                    cwd,
                                    mcp_servers,
                                    meta,
                                    prompt_history: Vec::new(),
                                    image_blocks: Vec::new(),
                                    replay_history: Vec::new(),
                                    load_count: 0,
                                    cancelled: false,
                                    current_model: Some("sim-default".to_owned()),
                                    current_mode: Some("default".to_owned()),
                                    created_at_ms: now_ms,
                                    last_active_ms: now_ms,
                                },
                            );
                            st.unsolicited_senders
                                .insert(session_id.clone(), unsolicited_tx.clone());
                            st.active_session_by_conn
                                .insert(connection_id, session_id.clone());
                            st.last_live_session_id = Some(session_id.clone());
                        }
                        current_session_id = Some(session_id.clone());
                        let available_models = self
                            .state
                            .lock()
                            .unwrap()
                            .available_models
                            .clone()
                            .unwrap_or_else(|| {
                                vec![
                                    json!({ "modelId": "sim-default", "name": "Sim Default" }),
                                    json!({ "modelId": "sim-fast", "name": "Sim Fast" }),
                                ]
                            });
                        let current_model_id = available_models
                            .first()
                            .and_then(|m| {
                                m.get("modelId")
                                    .or_else(|| m.get("id"))
                                    .and_then(Value::as_str)
                            })
                            .unwrap_or("sim-default")
                            .to_owned();
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "sessionId": session_id,
                                "models": {
                                    "currentModelId": current_model_id,
                                    "availableModels": available_models
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "accept-edits", "name": "Accept edits" },
                                        { "id": "auto", "name": "Auto" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                }
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                        let commands_note = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "method": "session/update",
                            "params": {
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "available_commands_update",
                                    "availableCommands": [
                                        {
                                            "name": "plan",
                                            "description": "Create a step-by-step plan before execution",
                                            "input": { "hint": "optional goal" },
                                            "kind": "command"
                                        },
                                        {
                                            "name": "compact",
                                            "description": "Compact conversation context",
                                            "kind": "command"
                                        },
                                        {
                                            "name": "goal",
                                            "description": "Run autonomously until the goal is achieved",
                                            "input": { "hint": "goal description" },
                                            "kind": "command"
                                        },
                                        {
                                            "name": "dst",
                                            "description": "Orchestrate Deterministic Simulation Testing",
                                            "kind": "skill"
                                        },
                                        {
                                            "name": "canban",
                                            "description": "Operate Canban cards, workflows, and reviews",
                                            "kind": "skill"
                                        }
                                    ]
                                }
                            }
                        });
                        if write_json_line(&mut agent_tx, &commands_note, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                "session/load" => {
                    if self.failpoints.check(FP_ACP_EOF_ON_SESSION_LOAD).is_err() {
                        break;
                    }
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_LOAD_UNSUPPORTED).is_err()
                            || self.state.lock().unwrap().reject_load_unsupported
                        {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "session/load not supported by simulated backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let session_id = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let now_ms = self.clock.now_ms();
                        let replay_updates = {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(&session_id) {
                                rec.load_count += 1;
                                rec.cancelled = false;
                                rec.last_active_ms = now_ms;
                                Some(rec.replay_history.clone())
                            } else {
                                None
                            }
                        };
                        if let Some(history) = replay_updates {
                            {
                                let mut st = self.state.lock().unwrap();
                                st.unsolicited_senders
                                    .insert(session_id.clone(), unsolicited_tx.clone());
                                st.active_session_by_conn
                                    .insert(connection_id, session_id.clone());
                                st.last_live_session_id = Some(session_id.clone());
                            }
                            current_session_id = Some(session_id.clone());
                            for replay_update in history {
                                let replay_note = json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": replay_update,
                                    }
                                });
                                if write_json_line(&mut agent_tx, &replay_note, chunk)
                                    .await
                                    .is_err()
                                {
                                    reader_task.abort();
                                    return;
                                }
                            }
                            let note = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "method": "session/update",
                                "params": {
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "session_loaded",
                                        "timestampMs": now_ms,
                                    }
                                }
                            });
                            if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                break;
                            }
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "sessionId": session_id }
                            });
                            if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                                break;
                            }
                        } else {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32002,
                                    "message": format!("unknown sessionId '{session_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "session/set_model" => {
                    if self.failpoints.check(FP_ACP_EOF_ON_SET_MODEL).is_err() {
                        break;
                    }
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_SET_MODEL_UNSUPPORTED).is_err() {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "session/set_model not supported by simulated backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let sid = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let model_id = params
                            .get("modelId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(sid) {
                                rec.current_model = (!model_id.is_empty()).then_some(model_id);
                                rec.last_active_ms = self.clock.now_ms();
                            }
                        }
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {}
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "session/set_mode" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_SET_MODE_UNSUPPORTED).is_err() {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "session/set_mode not supported by simulated backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let sid = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let mode_id = params
                            .get("modeId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(sid) {
                                rec.current_mode = (!mode_id.is_empty()).then_some(mode_id);
                                rec.last_active_ms = self.clock.now_ms();
                            }
                        }
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {}
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "session/cancel" => {
                    if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                        let mut st = self.state.lock().unwrap();
                        st.received_cancels.push(sid.to_owned());
                        if let Some(rec) = st.sessions.get_mut(sid) {
                            rec.cancelled = true;
                            rec.last_active_ms = self.clock.now_ms();
                        }
                    }
                }
                "session/prompt" => {
                    let Some(initial_req_id) = id else {
                        continue;
                    };
                    let initial_session_id = params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let (initial_thread_id, _, _) = extract_canban_meta(&params);
                    let concurrency_key =
                        initial_thread_id.unwrap_or_else(|| initial_session_id.clone());
                    let _active_prompt_guard =
                        ActivePromptGuard::enter(Arc::clone(&self.state), concurrency_key);

                    let mut current_req_id = initial_req_id;
                    let mut current_params = params;
                    let mut is_steered_prompt = false;
                    let mut abort_connection = false;
                    let mut baton_session_id;
                    let mut baton_prompt_seqs: Vec<u64> = Vec::new();

                    loop {
                        let req_id = current_req_id;
                        let params = current_params;
                        let session_id = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        baton_session_id = session_id.clone();
                        let (meta_thread_id, meta_trigger_msg_id, meta_client_req_key) =
                            extract_canban_meta(&params);
                        let prompt_received_at_ms = self.clock.now_ms();
                        let prompt_blocks = extract_prompt_blocks(&params);
                        let prompt_text = prompt_blocks.join("\n");
                        let prompt_images = extract_prompt_images(&params);
                        let (prompt_seq, telemetry_idx, turn) = {
                            let mut st = self.state.lock().unwrap();
                            let prompt_seq = st.next_prompt_seq(&session_id);
                            if !prompt_images.is_empty() {
                                st.received_image_blocks
                                    .extend(prompt_images.iter().cloned());
                            }
                            let (turn_index, system_prompt_text) =
                                if let Some(rec) = st.sessions.get(&session_id) {
                                    (
                                        rec.prompt_history.len(),
                                        extract_system_prompt_text(rec.meta.as_ref()),
                                    )
                                } else {
                                    (
                                        st.prompt_telemetry
                                            .iter()
                                            .filter(|t| t.session_id == session_id)
                                            .count(),
                                        None,
                                    )
                                };
                            let prompt_bytes: usize = prompt_blocks.iter().map(String::len).sum();
                            let system_prompt_bytes =
                                system_prompt_text.as_deref().map_or(0, str::len);
                            let telemetry_idx = st.prompt_telemetry.len();
                            st.prompt_telemetry.push(SimAcpPromptTelemetry {
                                session_id: session_id.clone(),
                                acp_session_id: session_id.clone(),
                                thread_id: meta_thread_id.clone(),
                                trigger_message_id: meta_trigger_msg_id.clone(),
                                client_request_key: meta_client_req_key.clone(),
                                prompt_seq,
                                prompt_received_at_ms,
                                completed_at_ms: None,
                                chunk_emitted_at_ms: Vec::new(),
                                turn_index,
                                system_prompt_text,
                                prompt_blocks,
                                prompt_bytes,
                                system_prompt_bytes,
                            });
                            if let Some(rec) = st.sessions.get_mut(&session_id) {
                                if !prompt_text.is_empty() {
                                    rec.replay_history.push(json!({
                                        "sessionUpdate": "user_message_chunk",
                                        "content": { "type": "text", "text": prompt_text },
                                    }));
                                }
                                rec.prompt_history.push(prompt_text.clone());
                                rec.image_blocks.extend(prompt_images);
                                rec.cancelled = false;
                                rec.last_active_ms = self.clock.now_ms();
                            }
                            let is_merge_queue = st
                                .sessions
                                .get(&session_id)
                                .is_some_and(|r| r.cwd.ends_with("_merge_queue"));
                            let turn = if st.hold_merge_queue_turns && is_merge_queue {
                                SimAcpScriptedTurn {
                                    permission_request: Some(SimAcpPermissionSpec::default()),
                                    ..SimAcpScriptedTurn::default()
                                }
                            } else if let Some(scripted) = st.scripted_turns.pop_front() {
                                scripted
                            } else if is_steered_prompt {
                                SimAcpScriptedTurn {
                                    updates: vec![json!({
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": {
                                            "type": "text",
                                            "text": format!(" [steered: {prompt_text}]")
                                        }
                                    })],
                                    ..SimAcpScriptedTurn::default()
                                }
                            } else {
                                SimAcpScriptedTurn::default()
                            };
                            (prompt_seq, telemetry_idx, turn)
                        };
                        baton_prompt_seqs.push(prompt_seq);

                        let mut updates = turn.updates;

                        // Scoped subagent failpoints (checked only on turns containing matching frames so
                        // armed-vs-fired coverage remains honest with zero vacuous fires).
                        if let Some((parent_idx, child_idx)) =
                            find_first_parent_child_pair(&updates)
                            && self
                                .failpoints
                                .check(FP_ACP_SUBAGENT_ORPHAN_CHILD_FIRST)
                                .is_err()
                        {
                            let child_frame = updates.remove(child_idx);
                            updates.insert(parent_idx, child_frame);
                        }

                        if has_subagent_tool_frames(&updates)
                            && self
                                .failpoints
                                .check(FP_ACP_SUBAGENT_DUPLICATE_AND_OUT_OF_ORDER)
                                .is_err()
                        {
                            inject_duplicate_and_out_of_order_frames(&mut updates);
                        }

                        let chunk = active_chunk_bytes(&self.failpoints, turn.partial_chunk_bytes);
                        let inject_malformed = turn.inject_malformed_line
                            || self.failpoints.check(FP_ACP_MALFORMED_JSON).is_err();
                        let inject_eof = turn.inject_mid_stream_eof
                            || self.failpoints.check(FP_ACP_MID_STREAM_EOF).is_err();
                        let inject_cancel_race = turn.cancel_race_yields > 0
                            || self.failpoints.check(FP_ACP_CANCEL_RACE).is_err();
                        let mut perm_spec = turn.permission_request;
                        if perm_spec.is_none()
                            && let Some(parent_id) = first_subagent_tool_call_id(&updates)
                            && self
                                .failpoints
                                .check(FP_ACP_SUBAGENT_PERMISSION_MID_CHILD)
                                .is_err()
                        {
                            perm_spec = Some(claude_mid_child_permission_spec(&parent_id));
                        }
                        if perm_spec.is_none()
                            && self.failpoints.check(FP_ACP_INTERLEAVE_PERMISSION).is_err()
                        {
                            perm_spec = Some(SimAcpPermissionSpec::default());
                        }

                        let mut cancelled = false;
                        let mut steered_next: Option<(Value, Value)> = None;
                        let mut turn_parent_parts: Vec<TurnEmittedPart> = Vec::new();
                        let mut inflight_pre_steer_chunk = turn.inflight_pre_steer_chunk;

                        if turn.pre_first_chunk_delay_ms > 0 {
                            let sleep = tokio::time::sleep(std::time::Duration::from_millis(
                                turn.pre_first_chunk_delay_ms,
                            ));
                            tokio::pin!(sleep);
                            loop {
                                tokio::select! {
                                    biased;
                                    maybe_msg = inbound_rx.recv() => {
                                        let Some(next_msg) = maybe_msg else {
                                            self.state
                                                .lock()
                                                .unwrap()
                                                .taint_turns(&session_id, &baton_prompt_seqs);
                                            reader_task.abort();
                                            return;
                                        };
                                        if is_cancel_for(&next_msg, &session_id) {
                                            cancelled = true;
                                            record_cancel(&self.state, &session_id, self.clock.now_ms());
                                            break;
                                        }
                                        if backend_kind == AcpBackendKind::Agy
                                            && let Some((steer_req_id, steer_params)) =
                                                extract_concurrent_prompt_for(&next_msg, &session_id)
                                        {
                                            // Record the concurrent prompt arrival even before chunk 0
                                            // (so startup-barrier tests can assert `prompt_received_at_ms
                                            // >= chunk_emitted_at_ms[0]`).
                                            self.state
                                                .lock()
                                                .unwrap()
                                                .received_requests
                                                .push(("session/prompt".to_owned(), steer_params.clone()));
                                            if let Some(inflight_text) = take_inflight_pre_steer_text(
                                                &mut inflight_pre_steer_chunk,
                                                &self.failpoints,
                                                prompt_seq,
                                            ) {
                                                let inflight_update = json!({
                                                    "sessionUpdate": "agent_message_chunk",
                                                    "content": { "type": "text", "text": inflight_text }
                                                });
                                                let (_, steer_trig_id, steer_req_key) =
                                                    extract_canban_meta(&steer_params);
                                                let emitted_at = self.clock.now_ms();
                                                {
                                                    let mut st = self.state.lock().unwrap();
                                                    if let Some(rec) = st.sessions.get_mut(&session_id) {
                                                        rec.replay_history.push(inflight_update.clone());
                                                    }
                                                    if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                                        tel.chunk_emitted_at_ms.push(emitted_at);
                                                    }
                                                }
                                                let note = build_session_update_note(&session_id, &inflight_update);
                                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                                    abort_connection = true;
                                                    break;
                                                }
                                                turn_parent_parts.push(TurnEmittedPart {
                                                    kind: SimAcpEmittedPartKind::Text,
                                                    text: inflight_text,
                                                    tool_call_id: None,
                                                    expected_tool_status: None,
                                                    expected_tool_output_markers: Vec::new(),
                                                    emitted_at_ms: emitted_at,
                                                    pre_steer_inflight: true,
                                                    steer_trigger_message_id: steer_trig_id,
                                                    steer_client_request_key: steer_req_key,
                                                });
                                            }
                                            if self.failpoints.check(FP_ACP_NATIVE_STEER_REJECT).is_err() {
                                                let err = json!({
                                                    "jsonrpc": JSONRPC_VERSION,
                                                    "id": steer_req_id,
                                                    "error": {
                                                        "code": -32603,
                                                        "message": "Simulated Agy prompt steer rejected",
                                                    }
                                                });
                                                if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                    abort_connection = true;
                                                    break;
                                                }
                                            } else {
                                                steered_next = Some((steer_req_id, steer_params));
                                                break;
                                            }
                                            continue;
                                        }
                                        if backend_kind != AcpBackendKind::Agy
                                            && let Some((concurrent_req_id, concurrent_params)) =
                                                extract_concurrent_prompt_for(&next_msg, &session_id)
                                        {
                                            self.state.lock().unwrap().received_requests.push((
                                                "session/prompt".to_owned(),
                                                concurrent_params,
                                            ));
                                            let err = concurrent_prompt_reject_error(
                                                backend_kind,
                                                concurrent_req_id,
                                            );
                                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                abort_connection = true;
                                                break;
                                            }
                                            continue;
                                        }
                                        record_inbound_permission_response(&next_msg, &self.state);
                                    }
                                    () = &mut sleep => {
                                        break;
                                    }
                                }
                            }
                            if abort_connection {
                                break;
                            }
                        }

                        // Determine how many initial updates to emit before a permission prompt or EOF:
                        // if `perm_spec` correlates to a specific parent subagent `toolCallId`, emit up
                        // through that parent spawn (at least 1 update) so correlation sees the live run.
                        let pre_perm_count = if updates.is_empty() {
                            0
                        } else if let Some(ref perm) = perm_spec
                            && let Some(corr) = extract_frame_parent_correlation(&perm.tool_call)
                            && let Some(pos) = updates.iter().position(|u| {
                                frame_tool_call_id(u).as_deref() == Some(corr.as_str())
                            })
                        {
                            pos + 1
                        } else {
                            1
                        };

                        if !cancelled && steered_next.is_none() {
                            for pre_update in updates.iter().take(pre_perm_count) {
                                {
                                    let mut st = self.state.lock().unwrap();
                                    if let Some(rec) = st.sessions.get_mut(&session_id) {
                                        rec.replay_history.push(pre_update.clone());
                                    }
                                    if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                        tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                                    }
                                }
                                let note = build_session_update_note(&session_id, pre_update);
                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                    reader_task.abort();
                                    return;
                                }
                                record_turn_update_part(
                                    backend_kind,
                                    &session_id,
                                    pre_update,
                                    self.clock.now_ms(),
                                    &mut turn_parent_parts,
                                );
                            }
                        }

                        if inject_eof {
                            // Abruptly drop duplex writer mid-stream to simulate process crash / EOF.
                            self.state
                                .lock()
                                .unwrap()
                                .taint_turns(&session_id, &baton_prompt_seqs);
                            abort_connection = true;
                            break;
                        }

                        if inject_malformed
                            && write_wire_bytes(&mut agent_tx, b"{malformed-acp-json-line\n", chunk)
                                .await
                                .is_err()
                        {
                            abort_connection = true;
                            break;
                        }

                        if !cancelled && steered_next.is_none() && inject_cancel_race {
                            let yields = turn.cancel_race_yields.max(4);
                            for _ in 0..yields {
                                tokio::task::yield_now().await;
                                while let Ok(next_msg) = inbound_rx.try_recv() {
                                    if is_cancel_for(&next_msg, &session_id) {
                                        cancelled = true;
                                        record_cancel(
                                            &self.state,
                                            &session_id,
                                            self.clock.now_ms(),
                                        );
                                    } else if backend_kind == AcpBackendKind::Agy
                                        && steered_next.is_none()
                                        && let Some((steer_req_id, steer_params)) =
                                            extract_concurrent_prompt_for(&next_msg, &session_id)
                                    {
                                        self.state.lock().unwrap().received_requests.push((
                                            "session/prompt".to_owned(),
                                            steer_params.clone(),
                                        ));
                                        if let Some(inflight_text) = take_inflight_pre_steer_text(
                                            &mut inflight_pre_steer_chunk,
                                            &self.failpoints,
                                            prompt_seq,
                                        ) {
                                            let inflight_update = json!({
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": { "type": "text", "text": inflight_text }
                                            });
                                            let (_, steer_trig_id, steer_req_key) =
                                                extract_canban_meta(&steer_params);
                                            let emitted_at = self.clock.now_ms();
                                            {
                                                let mut st = self.state.lock().unwrap();
                                                if let Some(rec) = st.sessions.get_mut(&session_id)
                                                {
                                                    rec.replay_history
                                                        .push(inflight_update.clone());
                                                }
                                                if let Some(tel) =
                                                    st.prompt_telemetry.get_mut(telemetry_idx)
                                                {
                                                    tel.chunk_emitted_at_ms.push(emitted_at);
                                                }
                                            }
                                            let note = build_session_update_note(
                                                &session_id,
                                                &inflight_update,
                                            );
                                            if write_json_line(&mut agent_tx, &note, chunk)
                                                .await
                                                .is_err()
                                            {
                                                abort_connection = true;
                                                break;
                                            }
                                            turn_parent_parts.push(TurnEmittedPart {
                                                kind: SimAcpEmittedPartKind::Text,
                                                text: inflight_text,
                                                tool_call_id: None,
                                                expected_tool_status: None,
                                                expected_tool_output_markers: Vec::new(),
                                                emitted_at_ms: emitted_at,
                                                pre_steer_inflight: true,
                                                steer_trigger_message_id: steer_trig_id,
                                                steer_client_request_key: steer_req_key,
                                            });
                                        }
                                        if self
                                            .failpoints
                                            .check(FP_ACP_NATIVE_STEER_REJECT)
                                            .is_err()
                                        {
                                            let err = json!({
                                                "jsonrpc": JSONRPC_VERSION,
                                                "id": steer_req_id,
                                                "error": {
                                                    "code": -32603,
                                                    "message": "Simulated Agy prompt steer rejected",
                                                }
                                            });
                                            if write_json_line(&mut agent_tx, &err, chunk)
                                                .await
                                                .is_err()
                                            {
                                                abort_connection = true;
                                                break;
                                            }
                                        } else {
                                            steered_next = Some((steer_req_id, steer_params));
                                        }
                                    } else if backend_kind != AcpBackendKind::Agy
                                        && let Some((concurrent_req_id, concurrent_params)) =
                                            extract_concurrent_prompt_for(&next_msg, &session_id)
                                    {
                                        self.state
                                            .lock()
                                            .unwrap()
                                            .received_requests
                                            .push(("session/prompt".to_owned(), concurrent_params));
                                        let err = concurrent_prompt_reject_error(
                                            backend_kind,
                                            concurrent_req_id,
                                        );
                                        if write_json_line(&mut agent_tx, &err, chunk)
                                            .await
                                            .is_err()
                                        {
                                            abort_connection = true;
                                            break;
                                        }
                                    } else {
                                        record_inbound_permission_response(&next_msg, &self.state);
                                    }
                                }
                                if cancelled || steered_next.is_some() || abort_connection {
                                    break;
                                }
                            }
                            if abort_connection {
                                break;
                            }
                        }

                        if !cancelled
                            && steered_next.is_none()
                            && let Some(perm) = perm_spec
                        {
                            let perm_id =
                                AcpJsonRpcId::String(format!("sim-perm-{}", self.id_gen.next_id()));
                            let mut perm_params = json!({
                                "sessionId": session_id,
                                "toolCall": perm.tool_call,
                                "options": perm.options,
                            });
                            if let Some(meta) = perm.tool_call.get("_meta").cloned() {
                                perm_params["_meta"] = meta;
                            }
                            let perm_req = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": perm_id,
                                "method": "session/request_permission",
                                "params": perm_params,
                            });
                            if write_json_line(&mut agent_tx, &perm_req, chunk)
                                .await
                                .is_err()
                            {
                                abort_connection = true;
                                break;
                            }

                            // Interleave a status update while awaiting the client's permission response.
                            let interleaved = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "method": "session/update",
                                "params": {
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "tool_call_update",
                                        "status": "waiting_permission",
                                    }
                                }
                            });
                            if write_json_line(&mut agent_tx, &interleaved, chunk)
                                .await
                                .is_err()
                            {
                                abort_connection = true;
                                break;
                            }

                            if self
                                .failpoints
                                .check(FP_ACP_EOF_WAITING_PERMISSION)
                                .is_err()
                            {
                                // Let the client receive the permission request before simulating EOF crash.
                                tokio::task::yield_now().await;
                                tokio::task::yield_now().await;
                                abort_connection = true;
                                break;
                            }

                            // Await either the matching permission response or a racing `session/cancel`.
                            // On `Agy`, reject any illegal concurrent `session/prompt` arriving during
                            // an unanswered permission request with JSON-RPC `-32603` (mirroring real
                            // `agy acp`).
                            loop {
                                let Some(next_msg) = inbound_rx.recv().await else {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                    reader_task.abort();
                                    return;
                                };
                                if is_cancel_for(&next_msg, &session_id) {
                                    cancelled = true;
                                    record_cancel(&self.state, &session_id, self.clock.now_ms());
                                    break;
                                }
                                if let Some((steer_req_id, steer_params)) =
                                    extract_concurrent_prompt_for(&next_msg, &session_id)
                                {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .received_requests
                                        .push(("session/prompt".to_owned(), steer_params));
                                    let err = if backend_kind == AcpBackendKind::Agy {
                                        json!({
                                            "jsonrpc": JSONRPC_VERSION,
                                            "id": steer_req_id,
                                            "error": {
                                                "code": -32603,
                                                "message": "Cannot steer while permission request is pending",
                                            }
                                        })
                                    } else {
                                        concurrent_prompt_reject_error(backend_kind, steer_req_id)
                                    };
                                    if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                        abort_connection = true;
                                        break;
                                    }
                                    continue;
                                }
                                if let Some((resp_id, outcome)) =
                                    record_inbound_permission_response(&next_msg, &self.state)
                                    && resp_id == perm_id
                                {
                                    if matches!(outcome.outcome, AcpPermissionOutcome::Cancelled) {
                                        cancelled = true;
                                    }
                                    break;
                                }
                            }
                            if abort_connection {
                                break;
                            }
                        }

                        if !cancelled && steered_next.is_none() {
                            for update in updates.iter().skip(pre_perm_count) {
                                if turn.inter_chunk_delay_ms > 0 {
                                    let sleep = tokio::time::sleep(
                                        std::time::Duration::from_millis(turn.inter_chunk_delay_ms),
                                    );
                                    tokio::pin!(sleep);
                                    loop {
                                        tokio::select! {
                                            biased;
                                            maybe_msg = inbound_rx.recv() => {
                                                let Some(next_msg) = maybe_msg else {
                                                    self.state
                                                        .lock()
                                                        .unwrap()
                                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                                    reader_task.abort();
                                                    return;
                                                };
                                                if is_cancel_for(&next_msg, &session_id) {
                                                    cancelled = true;
                                                    record_cancel(&self.state, &session_id, self.clock.now_ms());
                                                    break;
                                                }
                                                if backend_kind == AcpBackendKind::Agy
                                                    && let Some((steer_req_id, steer_params)) =
                                                        extract_concurrent_prompt_for(&next_msg, &session_id)
                                                {
                                                    self.state.lock().unwrap().received_requests.push((
                                                        "session/prompt".to_owned(),
                                                        steer_params.clone(),
                                                    ));
                                                    if let Some(inflight_text) = take_inflight_pre_steer_text(
                                                        &mut inflight_pre_steer_chunk,
                                                        &self.failpoints,
                                                        prompt_seq,
                                                    ) {
                                                        let inflight_update = json!({
                                                            "sessionUpdate": "agent_message_chunk",
                                                            "content": { "type": "text", "text": inflight_text }
                                                        });
                                                        let (_, steer_trig_id, steer_req_key) =
                                                            extract_canban_meta(&steer_params);
                                                        let emitted_at = self.clock.now_ms();
                                                        {
                                                            let mut st = self.state.lock().unwrap();
                                                            if let Some(rec) = st.sessions.get_mut(&session_id) {
                                                                rec.replay_history.push(inflight_update.clone());
                                                            }
                                                            if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                                                tel.chunk_emitted_at_ms.push(emitted_at);
                                                            }
                                                        }
                                                        let note = build_session_update_note(&session_id, &inflight_update);
                                                        if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                                            abort_connection = true;
                                                            break;
                                                        }
                                                        turn_parent_parts.push(TurnEmittedPart {
                                                            kind: SimAcpEmittedPartKind::Text,
                                                            text: inflight_text,
                                                            tool_call_id: None,
                                                            expected_tool_status: None,
                                                            expected_tool_output_markers: Vec::new(),
                                                            emitted_at_ms: emitted_at,
                                                            pre_steer_inflight: true,
                                                            steer_trigger_message_id: steer_trig_id,
                                                            steer_client_request_key: steer_req_key,
                                                        });
                                                    }
                                                    if self.failpoints.check(FP_ACP_NATIVE_STEER_REJECT).is_err() {
                                                        let err = json!({
                                                            "jsonrpc": JSONRPC_VERSION,
                                                            "id": steer_req_id,
                                                            "error": {
                                                                "code": -32603,
                                                                "message": "Simulated Agy prompt steer rejected",
                                                            }
                                                        });
                                                        if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                            abort_connection = true;
                                                            break;
                                                        }
                                                        continue;
                                                    }
                                                    steered_next = Some((steer_req_id, steer_params));
                                                    break;
                                                }
                                                if backend_kind != AcpBackendKind::Agy
                                                    && let Some((concurrent_req_id, concurrent_params)) =
                                                        extract_concurrent_prompt_for(&next_msg, &session_id)
                                                {
                                                    self.state.lock().unwrap().received_requests.push((
                                                        "session/prompt".to_owned(),
                                                        concurrent_params,
                                                    ));
                                                    let err = concurrent_prompt_reject_error(
                                                        backend_kind,
                                                        concurrent_req_id,
                                                    );
                                                    if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                                        abort_connection = true;
                                                        break;
                                                    }
                                                    continue;
                                                }
                                                record_inbound_permission_response(&next_msg, &self.state);
                                            }
                                            () = &mut sleep => {
                                                break;
                                            }
                                        }
                                    }
                                    if cancelled || steered_next.is_some() || abort_connection {
                                        break;
                                    }
                                }
                                {
                                    let mut st = self.state.lock().unwrap();
                                    if let Some(rec) = st.sessions.get_mut(&session_id) {
                                        rec.replay_history.push(update.clone());
                                    }
                                    if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                        tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                                    }
                                }
                                let note = build_session_update_note(&session_id, update);
                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                    self.state
                                        .lock()
                                        .unwrap()
                                        .taint_turns(&session_id, &baton_prompt_seqs);
                                    reader_task.abort();
                                    return;
                                }
                                record_turn_update_part(
                                    backend_kind,
                                    &session_id,
                                    update,
                                    self.clock.now_ms(),
                                    &mut turn_parent_parts,
                                );
                            }
                            if abort_connection {
                                self.state
                                    .lock()
                                    .unwrap()
                                    .taint_turns(&session_id, &baton_prompt_seqs);
                                break;
                            }
                        }

                        if let Some((next_req_id, next_params)) = steered_next {
                            // Real `agy acp` concurrent `session/prompt` baton-handoff:
                            // resolve P1 cleanly with `end_turn` (ZERO cancel, ZERO swarm kill) and
                            // continue streaming under P2 in the next iteration!
                            let steer_text = extract_prompt_blocks(&next_params).join("\n");
                            let (_, _, meta_req_key) = extract_canban_meta(&next_params);
                            let handoff_usage = turn.usage.clone().unwrap_or_else(
                                || json!({ "inputTokens": 42, "outputTokens": 18 }),
                            );
                            let handoff_resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "stopReason": "end_turn",
                                    "usage": handoff_usage,
                                }
                            });
                            if write_json_line(&mut agent_tx, &handoff_resp, chunk)
                                .await
                                .is_err()
                            {
                                abort_connection = true;
                                break;
                            }
                            {
                                let mut st = self.state.lock().unwrap();
                                st.native_steer_count += 1;
                                st.prompt_steer_count += 1;
                                st.steer_telemetry.push(SimAcpSteerTelemetry {
                                    child_session_id: session_id.clone(),
                                    expected_turn_id: format!("prompt-baton-{telemetry_idx}"),
                                    client_request_key: meta_req_key,
                                    text: steer_text,
                                    received_at_ms: self.clock.now_ms(),
                                });
                                let tainted = st.tainted_connections.contains(&connection_id);
                                for part in turn_parent_parts {
                                    st.emitted_parent_replies.push(SimAcpEmittedReply {
                                        session_id: session_id.clone(),
                                        thread_id: meta_thread_id.clone(),
                                        trigger_message_id: meta_trigger_msg_id.clone(),
                                        client_request_key: meta_client_req_key.clone(),
                                        prompt_seq,
                                        is_steer_reply: is_steered_prompt,
                                        emitted_at_ms: part.emitted_at_ms,
                                        kind: part.kind,
                                        text: part.text,
                                        tool_call_id: part.tool_call_id,
                                        expected_tool_status: part.expected_tool_status,
                                        expected_tool_output_markers: part
                                            .expected_tool_output_markers,
                                        pre_steer_inflight: part.pre_steer_inflight,
                                        steer_trigger_message_id: part.steer_trigger_message_id,
                                        steer_client_request_key: part.steer_client_request_key,
                                        unsolicited: false,
                                        tainted,
                                        conn_crashed: tainted,
                                    });
                                }
                                if let Some(tel) = st.prompt_telemetry.get_mut(telemetry_idx) {
                                    tel.completed_at_ms = Some(self.clock.now_ms());
                                }
                            }
                            current_req_id = next_req_id;
                            current_params = next_params;
                            is_steered_prompt = true;
                            continue;
                        }

                        if cancelled && turn.cancel_settle_delay_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                turn.cancel_settle_delay_ms,
                            ))
                            .await;
                        }

                        let is_cancelled_turn =
                            cancelled || turn.stop_reason.eq_ignore_ascii_case("cancelled");
                        if is_cancelled_turn {
                            self.state
                                .lock()
                                .unwrap()
                                .taint_turns(&session_id, &baton_prompt_seqs);
                        }

                        if let Some(tel) = self
                            .state
                            .lock()
                            .unwrap()
                            .prompt_telemetry
                            .get_mut(telemetry_idx)
                        {
                            tel.completed_at_ms = Some(self.clock.now_ms());
                        }
                        let resp = if cancelled
                            && self
                                .failpoints
                                .check(FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR)
                                .is_err()
                        {
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32800,
                                    "message": "Request cancelled",
                                }
                            })
                        } else {
                            let stop_reason = if cancelled {
                                "cancelled".to_owned()
                            } else {
                                turn.stop_reason
                            };
                            let result_usage = turn.usage.unwrap_or_else(
                                || json!({ "inputTokens": 42, "outputTokens": 18 }),
                            );
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "stopReason": stop_reason,
                                    "usage": result_usage,
                                }
                            })
                        };
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            abort_connection = true;
                        } else {
                            let started_tool_ids: std::collections::BTreeSet<String> =
                                turn_parent_parts
                                    .iter()
                                    .filter(|p| p.kind == SimAcpEmittedPartKind::ToolCall)
                                    .filter_map(|p| p.tool_call_id.clone())
                                    .collect();
                            if !turn_parent_parts.is_empty() {
                                let mut st = self.state.lock().unwrap();
                                let conn_tainted = st.tainted_connections.contains(&connection_id);
                                for part in turn_parent_parts {
                                    if is_cancelled_turn && !part.pre_steer_inflight {
                                        continue;
                                    }
                                    st.emitted_parent_replies.push(SimAcpEmittedReply {
                                        session_id: session_id.clone(),
                                        thread_id: meta_thread_id.clone(),
                                        trigger_message_id: meta_trigger_msg_id.clone(),
                                        client_request_key: meta_client_req_key.clone(),
                                        prompt_seq,
                                        is_steer_reply: is_steered_prompt,
                                        emitted_at_ms: part.emitted_at_ms,
                                        kind: part.kind,
                                        text: part.text,
                                        tool_call_id: part.tool_call_id,
                                        expected_tool_status: part.expected_tool_status,
                                        expected_tool_output_markers: part
                                            .expected_tool_output_markers,
                                        pre_steer_inflight: part.pre_steer_inflight,
                                        steer_trigger_message_id: part.steer_trigger_message_id,
                                        steer_client_request_key: part.steer_client_request_key,
                                        unsolicited: false,
                                        tainted: conn_tainted || is_cancelled_turn,
                                        conn_crashed: conn_tainted,
                                    });
                                }
                            }
                            if cancelled {
                                let mut trailing = turn.post_cancel_trailing_updates;
                                if trailing.is_empty()
                                    && self
                                        .failpoints
                                        .check(FP_ACP_POST_CANCEL_TRAILING_UPDATE)
                                        .is_err()
                                {
                                    trailing.push(json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {
                                        "type": "text",
                                        "text": format!(" [post-cancel-trailing-flush-{prompt_seq}]")
                                    }
                                }));
                                }
                                for trail_update in trailing {
                                    // Yield briefly so the client settles `session/prompt` first,
                                    // reproducing the real `pi-acp` post-settle trailing flush race.
                                    tokio::task::yield_now().await;
                                    let note =
                                        build_session_update_note(&session_id, &trail_update);
                                    if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                        abort_connection = true;
                                        break;
                                    }
                                    if let Some((kind, text, tool_call_id)) =
                                        extract_post_cancel_trailing_part(
                                            backend_kind,
                                            &session_id,
                                            &trail_update,
                                        )
                                    {
                                        let was_started_before_cancel = tool_call_id
                                            .as_deref()
                                            .is_some_and(|cid| started_tool_ids.contains(cid));
                                        self.state
                                            .lock()
                                            .unwrap()
                                            .post_cancel_trailing_emissions
                                            .push(SimAcpPostCancelTrailing {
                                                session_id: session_id.clone(),
                                                thread_id: meta_thread_id.clone(),
                                                prompt_seq,
                                                emitted_at_ms: self.clock.now_ms(),
                                                kind,
                                                text,
                                                tool_call_id,
                                                was_started_before_cancel,
                                            });
                                    }
                                }
                            }
                        }
                        break;
                    }
                    if abort_connection {
                        self.state
                            .lock()
                            .unwrap()
                            .taint_turns(&baton_session_id, &baton_prompt_seqs);
                        break;
                    }
                }
                other => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let err = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "error": {
                                "code": -32601,
                                "message": format!("method '{other}' not found in SimAcpTransport")
                            }
                        });
                        if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }

        if let Some(ref cur_sid) = current_session_id {
            let mut st = self.state.lock().unwrap();
            st.unsolicited_senders.remove(cur_sid);
        }
        reader_task.abort();
    }
}

fn extract_system_prompt_text(meta: Option<&Value>) -> Option<String> {
    let meta = meta?;
    meta.pointer("/antigravity/systemPrompt/append")
        .and_then(Value::as_str)
        .or_else(|| {
            meta.pointer("/antigravity/systemPrompt")
                .and_then(Value::as_str)
        })
        .or_else(|| meta.pointer("/systemPrompt/append").and_then(Value::as_str))
        .or_else(|| meta.pointer("/systemPrompt").and_then(Value::as_str))
        .map(str::to_owned)
}

fn extract_prompt_blocks(params: &Value) -> Vec<String> {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_prompt_images(params: &Value) -> Vec<(String, String)> {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                .filter_map(|b| {
                    let mime = b.get("mimeType").and_then(Value::as_str)?.to_owned();
                    let data = b.get("data").and_then(Value::as_str)?.to_owned();
                    Some((mime, data))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_cancel_for(msg: &Value, session_id: &str) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("session/cancel")
        && msg
            .get("params")
            .and_then(|p| p.get("sessionId"))
            .and_then(Value::as_str)
            == Some(session_id)
}

fn extract_concurrent_prompt_for(msg: &Value, session_id: &str) -> Option<(Value, Value)> {
    if msg.get("method").and_then(Value::as_str) != Some("session/prompt") {
        return None;
    }
    let req_id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    if params.get("sessionId").and_then(Value::as_str) != Some(session_id) {
        return None;
    }
    Some((req_id, params))
}

fn record_cancel(state: &Arc<Mutex<SimAcpState>>, session_id: &str, now_ms: u64) {
    let mut st = state.lock().unwrap();
    st.received_cancels.push(session_id.to_owned());
    if let Some(rec) = st.sessions.get_mut(session_id) {
        rec.cancelled = true;
        rec.last_active_ms = now_ms;
    }
}

struct TurnEmittedPart {
    kind: SimAcpEmittedPartKind,
    text: String,
    tool_call_id: Option<String>,
    expected_tool_status: Option<String>,
    expected_tool_output_markers: Vec<String>,
    emitted_at_ms: u64,
    pre_steer_inflight: bool,
    steer_trigger_message_id: Option<String>,
    steer_client_request_key: Option<String>,
}

fn concurrent_prompt_reject_error(backend_kind: AcpBackendKind, req_id: Value) -> Value {
    let message = match backend_kind {
        AcpBackendKind::Pi => {
            "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
        }
        _ => "Agent is already processing an active prompt",
    };
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": req_id,
        "error": {
            "code": -32603,
            "message": message,
        }
    })
}

fn extract_tool_status(update: &Value) -> Option<String> {
    update
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn push_unique_marker(out: &mut Vec<String>, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_owned());
    }
}

fn extract_tool_output_markers(update: &Value) -> Vec<String> {
    let mut markers = Vec::new();
    if let Some(raw) = update.get("rawOutput").or_else(|| update.get("output")) {
        if let Some(s) = raw.as_str() {
            push_unique_marker(&mut markers, s);
        }
        if let Some(obj) = raw.as_object() {
            for key in ["text", "summary", "output", "message"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    push_unique_marker(&mut markers, s);
                }
            }
        }
    }
    if let Some(items) = update.get("content").and_then(Value::as_array) {
        for item in items {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "content"
                && let Some(text) = item
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
            {
                push_unique_marker(&mut markers, text);
            }
            if kind == "diff" {
                if let Some(new_text) = item.get("newText").and_then(Value::as_str) {
                    push_unique_marker(&mut markers, new_text);
                }
                if let Some(path) = item.get("path").and_then(Value::as_str) {
                    push_unique_marker(&mut markers, path);
                }
            }
        }
    }
    markers
}

fn extract_post_cancel_trailing_part(
    backend_kind: AcpBackendKind,
    session_id: &str,
    update: &Value,
) -> Option<(SimAcpEmittedPartKind, String, Option<String>)> {
    if let Some(part) = extract_parent_emitted_part(backend_kind, session_id, update) {
        return Some(part);
    }
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)?;
    if kind == "tool_call_update" {
        let call_id = update
            .get("toolCallId")
            .or_else(|| update.get("tool_call_id"))
            .or_else(|| update.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let title = update
            .get("title")
            .or_else(|| update.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(call_id);
        return Some((
            SimAcpEmittedPartKind::ToolCall,
            title.to_owned(),
            Some(call_id.to_owned()),
        ));
    }
    None
}

fn record_turn_update_part(
    backend_kind: AcpBackendKind,
    session_id: &str,
    update: &Value,
    emitted_at_ms: u64,
    parts: &mut Vec<TurnEmittedPart>,
) {
    let kind_str = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind_str == "tool_call_update" {
        if let Some(call_id) = update
            .get("toolCallId")
            .or_else(|| update.get("tool_call_id"))
            .or_else(|| update.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Some(existing) = parts.iter_mut().rev().find(|p| {
                p.kind == SimAcpEmittedPartKind::ToolCall
                    && p.tool_call_id.as_deref() == Some(call_id)
            })
        {
            if let Some(status) = extract_tool_status(update) {
                existing.expected_tool_status = Some(status);
            }
            for marker in extract_tool_output_markers(update) {
                push_unique_marker(&mut existing.expected_tool_output_markers, &marker);
            }
        }
        return;
    }
    if let Some((kind, text, tool_call_id)) =
        extract_parent_emitted_part(backend_kind, session_id, update)
    {
        let expected_tool_status = (kind == SimAcpEmittedPartKind::ToolCall)
            .then(|| extract_tool_status(update))
            .flatten();
        let expected_tool_output_markers = if kind == SimAcpEmittedPartKind::ToolCall {
            extract_tool_output_markers(update)
        } else {
            Vec::new()
        };
        parts.push(TurnEmittedPart {
            kind,
            text,
            tool_call_id,
            expected_tool_status,
            expected_tool_output_markers,
            emitted_at_ms,
            pre_steer_inflight: false,
            steer_trigger_message_id: None,
            steer_client_request_key: None,
        });
    }
}

fn take_inflight_pre_steer_text(
    scripted: &mut Option<String>,
    failpoints: &Failpoints,
    prompt_seq: u64,
) -> Option<String> {
    if let Some(text) = scripted.take() {
        return (!text.is_empty()).then_some(text);
    }
    if failpoints.check(FP_ACP_INFLIGHT_PRE_STEER_CHUNK).is_err() {
        return Some(format!(" [inflight-pre-steer-p1-{prompt_seq}]"));
    }
    None
}

fn is_swarm_or_team_control_tool(title: &str) -> bool {
    matches!(
        title,
        "swarm"
            | "post_message"
            | "read_board"
            | "swarm_wait"
            | "swarm_add"
            | "swarm_kill"
            | "TeamCreate"
            | "TeammateTool"
            | "TaskCreate"
            | "SendMessage"
            | "TaskUpdate"
            | "TeamDelete"
    )
}

fn extract_parent_emitted_part(
    backend_kind: AcpBackendKind,
    session_id: &str,
    update: &Value,
) -> Option<(SimAcpEmittedPartKind, String, Option<String>)> {
    if update.get("codexNotification").is_some() {
        return None;
    }
    if extract_frame_parent_correlation(update).is_some() {
        return None;
    }
    if let Some(override_sid) = update
        .get("sessionId")
        .or_else(|| update.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && override_sid != session_id
    {
        return None;
    }
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)?;
    match kind {
        "agent_message_chunk" | "text_delta" | "text" => {
            let chunk = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))?;
            (!chunk.is_empty()).then(|| (SimAcpEmittedPartKind::Text, chunk.to_owned(), None))
        }
        "agent_thought_chunk" | "thinking_delta" | "thinking" => {
            let chunk = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))?;
            (!chunk.is_empty()).then(|| (SimAcpEmittedPartKind::Thought, chunk.to_owned(), None))
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("tool_call_id"))
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let title = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(call_id);
            if backend_kind != AcpBackendKind::Pi && is_swarm_or_team_control_tool(title) {
                return None;
            }
            Some((
                SimAcpEmittedPartKind::ToolCall,
                title.to_owned(),
                Some(call_id.to_owned()),
            ))
        }
        _ => None,
    }
}

fn record_inbound_permission_response(
    msg: &Value,
    state: &Arc<Mutex<SimAcpState>>,
) -> Option<(AcpJsonRpcId, AcpPermissionResponse)> {
    let id_val = msg.get("id")?.clone();
    let result_val = msg.get("result")?.clone();
    let req_id: AcpJsonRpcId = serde_json::from_value(id_val).ok()?;
    let resp: AcpPermissionResponse = serde_json::from_value(result_val).ok()?;
    state
        .lock()
        .unwrap()
        .received_permission_responses
        .push((req_id.clone(), resp.clone()));
    Some((req_id, resp))
}

impl SimAcpTransport {
    async fn run_codex_app_server_agent(self, agent_rx: DuplexStream, mut agent_tx: DuplexStream) {
        let proc_guard = ActiveProcessGuard::enter(Arc::clone(&self.state));
        let connection_id = proc_guard.connection_id;
        let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<Value>();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(agent_rx);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                            && inbound_tx.send(val).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        while let Some(msg) = inbound_rx.recv().await {
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                record_codex_approval_response(&msg, &self.state);
                continue;
            };
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            self.state
                .lock()
                .unwrap()
                .received_requests
                .push((method.to_owned(), params.clone()));

            match method {
                "initialize" => {
                    if self.failpoints.check(FP_ACP_EOF_ON_INITIALIZE).is_err() {
                        break;
                    }
                    if let Some(req_id) = id {
                        let hs_delay = self.state.lock().unwrap().handshake_delay_ms;
                        if hs_delay > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(hs_delay)).await;
                        }
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "userAgent": format!("{}-codex-sim/1.0", self.backend_name),
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "initialized" => {}
                "thread/start" => {
                    if let Some(req_id) = id {
                        let thread_id = format!("thr-sim-{}", self.id_gen.next_id());
                        let cwd = params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let mcp_servers = extract_codex_mcp_servers(&params);
                        let now_ms = self.clock.now_ms();
                        let start_defaults = {
                            let mut st = self.state.lock().unwrap();
                            st.sessions.insert(
                                thread_id.clone(),
                                SimAcpSessionRecord {
                                    session_id: thread_id.clone(),
                                    cwd,
                                    mcp_servers,
                                    meta: None,
                                    prompt_history: Vec::new(),
                                    image_blocks: Vec::new(),
                                    replay_history: Vec::new(),
                                    load_count: 0,
                                    cancelled: false,
                                    current_model: None,
                                    current_mode: None,
                                    created_at_ms: now_ms,
                                    last_active_ms: now_ms,
                                },
                            );
                            st.active_session_by_conn
                                .insert(connection_id, thread_id.clone());
                            st.codex_thread_start_defaults.clone()
                        };
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let mut result_obj = json!({
                            "thread": { "id": thread_id }
                        });
                        if let Some((default_model, default_effort)) = start_defaults {
                            if let Some(m) = default_model {
                                result_obj["model"] = Value::String(m);
                            }
                            if let Some(e) = default_effort {
                                result_obj["reasoningEffort"] = Value::String(e);
                            }
                        }
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": result_obj
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "thread/resume" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if self.failpoints.check(FP_ACP_LOAD_UNSUPPORTED).is_err() {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "thread/resume not supported by simulated codex backend"
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let now_ms = self.clock.now_ms();
                        let found = {
                            let mut st = self.state.lock().unwrap();
                            if let Some(rec) = st.sessions.get_mut(&thread_id) {
                                rec.load_count += 1;
                                rec.cancelled = false;
                                rec.last_active_ms = now_ms;
                                st.active_session_by_conn
                                    .insert(connection_id, thread_id.clone());
                                true
                            } else if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                                child.resumed_count += 1;
                                child.status = "active".to_owned();
                                true
                            } else {
                                false
                            }
                        };
                        if found {
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "thread": { "id": thread_id } }
                            });
                            if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                                break;
                            }
                        } else {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32002,
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "thread/read" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if let Err(err_msg) = self
                            .failpoints
                            .check(FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT)
                        {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32050,
                                    "message": format!("thread/read failed: {err_msg}")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let now_sec = self.clock.now_ms() / 1000;
                        let thread_json = {
                            let st = self.state.lock().unwrap();
                            if let Some(child) = st.codex_child_threads.get(&thread_id) {
                                let status_type = if child.status.trim().is_empty() {
                                    "idle"
                                } else {
                                    child.status.as_str()
                                };
                                let status_obj = if status_type == "active" {
                                    json!({ "type": "active", "activeFlags": [] })
                                } else {
                                    json!({ "type": status_type })
                                };
                                Some(json!({
                                    "id": child.thread_id,
                                    "parentThreadId": child.parent_thread_id,
                                    "agentRole": child.agent_role,
                                    "agentNickname": child.agent_nickname,
                                    "model": child.model,
                                    "reasoningEffort": child.reasoning_effort,
                                    "createdAt": now_sec,
                                    "status": status_obj,
                                    "source": {
                                        "subAgent": {
                                            "thread_spawn": {
                                                "parent_thread_id": child.parent_thread_id.clone().unwrap_or_default(),
                                                "depth": child.depth.max(1),
                                                "agent_path": child.agent_path,
                                                "agent_role": child.agent_role,
                                                "agent_nickname": child.agent_nickname,
                                            }
                                        }
                                    },
                                    "turns": [],
                                }))
                            } else {
                                st.sessions.get(&thread_id).map(|rec| {
                                    json!({
                                        "id": rec.session_id,
                                        "createdAt": rec.created_at_ms / 1000,
                                        "status": { "type": "idle" },
                                        "turns": [],
                                    })
                                })
                            }
                        };
                        if let Some(thread_obj) = thread_json {
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "thread": thread_obj }
                            });
                            if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                                break;
                            }
                        } else {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32002,
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "thread/turns/list" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let sort_desc = params
                            .get("sortDirection")
                            .and_then(Value::as_str)
                            .unwrap_or("desc")
                            == "desc";
                        let limit = params
                            .get("limit")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(50)
                            .clamp(1, 200);
                        let offset = params
                            .get("cursor")
                            .and_then(Value::as_str)
                            .and_then(|c| c.strip_prefix("turn-off:"))
                            .and_then(|n| n.parse::<usize>().ok())
                            .unwrap_or(0);
                        let turns_opt = {
                            let st = self.state.lock().unwrap();
                            st.codex_child_threads
                                .get(&thread_id)
                                .map(|c| c.turns.clone())
                        };
                        if let Some(mut turns) = turns_opt {
                            if sort_desc {
                                turns.reverse();
                            }
                            let total = turns.len();
                            let page: Vec<Value> = turns
                                .into_iter()
                                .skip(offset)
                                .take(limit)
                                .map(|t| json!({ "id": t.id, "status": t.status, "items": [] }))
                                .collect();
                            let next_off = offset + page.len();
                            let next_cursor =
                                (next_off < total).then(|| format!("turn-off:{next_off}"));
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "data": page,
                                    "nextCursor": next_cursor,
                                    "backwardsCursor": Value::Null,
                                }
                            });
                            if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                                break;
                            }
                        } else {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32002,
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "thread/items/list" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        if let Err(err_msg) = self
                            .failpoints
                            .check(FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT)
                        {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32050,
                                    "message": format!("thread/items/list failed: {err_msg}")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let turn_filter = params
                            .get("turnId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let sort_desc = params
                            .get("sortDirection")
                            .and_then(Value::as_str)
                            .unwrap_or("asc")
                            == "desc";
                        let limit = params
                            .get("limit")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(50)
                            .clamp(1, 200);
                        let offset = params
                            .get("cursor")
                            .and_then(Value::as_str)
                            .and_then(|c| c.strip_prefix("item-off:"))
                            .and_then(|n| n.parse::<usize>().ok())
                            .unwrap_or(0);
                        let items_opt = {
                            let st = self.state.lock().unwrap();
                            st.codex_child_threads
                                .get(&thread_id)
                                .map(|c| c.items.clone())
                        };
                        if let Some(mut items) = items_opt {
                            if let Some(ref tf) = turn_filter {
                                items.retain(|entry| {
                                    entry.get("turnId").and_then(Value::as_str) == Some(tf.as_str())
                                });
                            }
                            if sort_desc {
                                items.reverse();
                            }
                            let total = items.len();
                            let page: Vec<Value> =
                                items.into_iter().skip(offset).take(limit).collect();
                            let next_off = offset + page.len();
                            let next_cursor =
                                (next_off < total).then(|| format!("item-off:{next_off}"));
                            let resp = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "data": page,
                                    "nextCursor": next_cursor,
                                    "backwardsCursor": Value::Null,
                                }
                            });
                            if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                                break;
                            }
                        } else {
                            let err = json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32002,
                                    "message": format!("unknown threadId '{thread_id}'")
                                }
                            });
                            if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                "turn/steer" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let expected_turn_id = params
                            .get("expectedTurnId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let text = extract_codex_prompt_blocks(&params).join("\n");
                        let (_, _, meta_req_key) = extract_canban_meta(&params);
                        let steer_req_key = meta_req_key.or_else(|| {
                            params
                                .get("clientRequestKey")
                                .or_else(|| params.get("client_request_key"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        });
                        let now_ms = self.clock.now_ms();
                        let steer_res: std::result::Result<String, String> = {
                            let mut st = self.state.lock().unwrap();
                            st.steer_telemetry.push(SimAcpSteerTelemetry {
                                child_session_id: thread_id.clone(),
                                expected_turn_id: expected_turn_id.clone(),
                                client_request_key: steer_req_key,
                                text: text.clone(),
                                received_at_ms: now_ms,
                            });
                            if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                                let active_matches = child
                                    .turns
                                    .iter()
                                    .any(|t| t.id == expected_turn_id && t.status == "inProgress");
                                if active_matches {
                                    child.steered_messages.push(text.clone());
                                    let item_idx = child.items.len() + 1;
                                    child.items.push(json!({
                                        "turnId": expected_turn_id,
                                        "startedAtMs": now_ms,
                                        "completedAtMs": now_ms,
                                        "item": {
                                            "type": "userMessage",
                                            "id": format!("steer-item-{item_idx}"),
                                            "content": [{ "type": "text", "text": text }],
                                        }
                                    }));
                                    Ok(expected_turn_id)
                                } else {
                                    Err(format!(
                                        "expectedTurnId '{expected_turn_id}' is not active on thread '{thread_id}'"
                                    ))
                                }
                            } else {
                                Err(format!("unknown threadId '{thread_id}'"))
                            }
                        };
                        let frame = match steer_res {
                            Ok(turn_id) => json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "turnId": turn_id }
                            }),
                            Err(msg) => json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": { "code": -32002, "message": msg }
                            }),
                        };
                        if write_json_line(&mut agent_tx, &frame, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "thread/unsubscribe" => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let status = {
                            let mut st = self.state.lock().unwrap();
                            if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                                child.unsubscribed_count += 1;
                                child.status = "notLoaded".to_owned();
                                for turn in &mut child.turns {
                                    if turn.status == "inProgress" {
                                        turn.status = "interrupted".to_owned();
                                    }
                                }
                                "unsubscribed"
                            } else {
                                "notLoaded"
                            }
                        };
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": { "status": status }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "turn/interrupt" => {
                    if let Some(tid) = params.get("threadId").and_then(Value::as_str) {
                        record_cancel(&self.state, tid, self.clock.now_ms());
                        let target_turn = params.get("turnId").and_then(Value::as_str);
                        let mut st = self.state.lock().unwrap();
                        if let Some(child) = st.codex_child_threads.get_mut(tid) {
                            child.interrupted_count += 1;
                            child.status = "idle".to_owned();
                            for turn in &mut child.turns {
                                if turn.status == "inProgress"
                                    && target_turn.is_none_or(|t| t == turn.id)
                                {
                                    turn.status = "interrupted".to_owned();
                                }
                            }
                        }
                    }
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {}
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "model/list" => {
                    if let Some(req_id) = id {
                        let (configured, page_size_opt) = {
                            let st = self.state.lock().unwrap();
                            (st.available_models.clone(), st.codex_model_list_page_size)
                        };
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = if let Some(models) = configured {
                            let all_data: Vec<Value> = models
                                .into_iter()
                                .enumerate()
                                .filter_map(|(idx, m)| {
                                    let mid = m
                                        .get("modelId")
                                        .or_else(|| m.get("model"))
                                        .or_else(|| m.get("id"))
                                        .and_then(Value::as_str)?
                                        .to_owned();
                                    let name = m
                                        .get("displayName")
                                        .or_else(|| m.get("name"))
                                        .and_then(Value::as_str)
                                        .unwrap_or(&mid)
                                        .to_owned();
                                    let is_default = m
                                        .get("isDefault")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(idx == 0);
                                    let mut obj = json!({
                                        "id": mid,
                                        "model": mid,
                                        "displayName": name,
                                        "isDefault": is_default,
                                    });
                                    if let Some(effs) = m.get("supportedReasoningEfforts") {
                                        obj["supportedReasoningEfforts"] = effs.clone();
                                    }
                                    if let Some(levels) = m.get("supported_reasoning_levels") {
                                        obj["supported_reasoning_levels"] = levels.clone();
                                    }
                                    if let Some(def_eff) = m.get("defaultReasoningEffort") {
                                        obj["defaultReasoningEffort"] = def_eff.clone();
                                    }
                                    if let Some(def_lvl) = m.get("default_reasoning_level") {
                                        obj["default_reasoning_level"] = def_lvl.clone();
                                    }
                                    if let Some(def_eff) = m.get("defaultEffort") {
                                        obj["defaultEffort"] = def_eff.clone();
                                    }
                                    Some(obj)
                                })
                                .collect();
                            let offset = params
                                .get("cursor")
                                .and_then(Value::as_str)
                                .and_then(|c| c.strip_prefix("page:"))
                                .and_then(|n| n.parse::<usize>().ok())
                                .unwrap_or(0)
                                .min(all_data.len());
                            let req_limit = params
                                .get("limit")
                                .and_then(Value::as_u64)
                                .map(|n| n as usize)
                                .filter(|&n| n > 0);
                            let effective_limit =
                                match (page_size_opt.filter(|&n| n > 0), req_limit) {
                                    (Some(p), Some(r)) => Some(p.min(r)),
                                    (Some(p), None) => Some(p),
                                    (None, r) => r,
                                };
                            let end = effective_limit
                                .map(|lim| offset.saturating_add(lim).min(all_data.len()))
                                .unwrap_or(all_data.len());
                            let page_data = all_data[offset..end].to_vec();
                            let mut result_obj = json!({ "data": page_data });
                            if end < all_data.len() {
                                result_obj["nextCursor"] = Value::String(format!("page:{end}"));
                            }
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": result_obj
                            })
                        } else {
                            json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": "method 'model/list' not found in SimAcpTransport (codex app-server)"
                                }
                            })
                        };
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "skills/list" => {
                    if let Some(req_id) = id {
                        let cwd = params
                            .get("cwds")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "data": [{
                                    "cwd": cwd,
                                    "skills": [
                                        {
                                            "name": "dst",
                                            "description": "Deterministic Simulation Testing workflow",
                                            "path": "/sim/skills/dst/SKILL.md",
                                            "scope": "user",
                                            "enabled": true
                                        },
                                        {
                                            "name": "disabled-skill",
                                            "description": "Disabled skill must be filtered",
                                            "path": "/sim/skills/disabled/SKILL.md",
                                            "scope": "user",
                                            "enabled": false
                                        }
                                    ]
                                }]
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                    }
                }
                "thread/compact/start" => {
                    if let Some(req_id) = id {
                        let thread_id = params
                            .get("threadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let compact_turn_id = format!("turn-compact-{}", self.id_gen.next_id());
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "turn": { "id": compact_turn_id },
                                "turnId": compact_turn_id,
                            }
                        });
                        if write_json_line(&mut agent_tx, &resp, chunk).await.is_err() {
                            break;
                        }
                        let done_notif = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "method": "turn/completed",
                            "params": {
                                "threadId": thread_id,
                                "turnId": compact_turn_id,
                                "turn": { "id": compact_turn_id, "status": "completed" },
                            }
                        });
                        if write_json_line(&mut agent_tx, &done_notif, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                "turn/start" => {
                    let Some(req_id) = id else {
                        continue;
                    };
                    let thread_id = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let turn_id = format!("turn-sim-{}", self.id_gen.next_id());
                    let prompt_blocks = extract_codex_prompt_blocks(&params);
                    let prompt_text = prompt_blocks.join("\n");

                    // Child thread `turn/start` (e.g. from `control_child(Resume { text })`)
                    // updates the simulated child thread directly without consuming a parent scripted turn.
                    let (child_meta_tid, child_meta_trig, child_meta_key) =
                        extract_canban_meta(&params);
                    let child_burst_count = {
                        let mut st = self.state.lock().unwrap();
                        if let Some(child) = st.codex_child_threads.get_mut(&thread_id) {
                            let now_ms = self.clock.now_ms();
                            child.status = "active".to_owned();
                            child.turns.push(SimCodexChildTurn {
                                id: turn_id.clone(),
                                status: "inProgress".to_owned(),
                            });
                            if !prompt_text.is_empty() {
                                let idx = child.items.len() + 1;
                                child.items.push(json!({
                                    "turnId": turn_id,
                                    "startedAtMs": now_ms,
                                    "completedAtMs": now_ms,
                                    "item": {
                                        "type": "userMessage",
                                        "id": format!("resume-item-{idx}"),
                                        "content": [{ "type": "text", "text": prompt_text }],
                                    }
                                }));
                            }
                            let burst = child.emit_stream_burst_on_start;
                            if child_meta_key.is_some() {
                                let prompt_bytes: usize =
                                    prompt_blocks.iter().map(String::len).sum();
                                let turn_index = st
                                    .prompt_telemetry
                                    .iter()
                                    .filter(|t| t.session_id == thread_id)
                                    .count();
                                let child_prompt_seq = st.next_prompt_seq(&thread_id);
                                st.prompt_telemetry.push(SimAcpPromptTelemetry {
                                    session_id: thread_id.clone(),
                                    acp_session_id: thread_id.clone(),
                                    thread_id: child_meta_tid.or_else(|| Some(thread_id.clone())),
                                    trigger_message_id: child_meta_trig,
                                    client_request_key: child_meta_key,
                                    prompt_seq: child_prompt_seq,
                                    prompt_received_at_ms: now_ms,
                                    completed_at_ms: Some(now_ms),
                                    chunk_emitted_at_ms: Vec::new(),
                                    turn_index,
                                    system_prompt_text: None,
                                    prompt_blocks: prompt_blocks.clone(),
                                    prompt_bytes,
                                    system_prompt_bytes: 0,
                                });
                            }
                            Some(burst)
                        } else {
                            None
                        }
                    };
                    if let Some(burst_count) = child_burst_count {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let start_resp = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "result": {
                                "turn": {
                                    "id": turn_id,
                                    "status": "inProgress",
                                }
                            }
                        });
                        if write_json_line(&mut agent_tx, &start_resp, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        // Emit child-thread streaming notifications (which must NOT leak into
                        // parent chat or deadlock `run_reader` when parent is idle).
                        for idx in 0..burst_count {
                            let child_notif = match idx % 3 {
                                0 => json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": turn_id,
                                        "itemId": format!("child-msg-{idx}"),
                                        "delta": format!("child-stream-chunk-{idx}"),
                                    }
                                }),
                                1 => json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "item/started",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": turn_id,
                                        "item": {
                                            "type": "commandExecution",
                                            "id": format!("child-cmd-{idx}"),
                                            "command": "echo child-isolated",
                                        }
                                    }
                                }),
                                _ => json!({
                                    "jsonrpc": JSONRPC_VERSION,
                                    "method": "turn/plan/updated",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": turn_id,
                                        "plan": [{ "step": "child private plan", "status": "in_progress" }],
                                    }
                                }),
                            };
                            if write_json_line(&mut agent_tx, &child_notif, chunk)
                                .await
                                .is_err()
                            {
                                reader_task.abort();
                                return;
                            }
                        }
                        continue;
                    }

                    let prompt_images = extract_codex_prompt_images(&params);
                    let (meta_thread_id, meta_trigger_msg_id, meta_client_req_key) =
                        extract_canban_meta(&params);
                    let concurrency_key =
                        meta_thread_id.clone().unwrap_or_else(|| thread_id.clone());
                    let _active_prompt_guard =
                        ActivePromptGuard::enter(Arc::clone(&self.state), concurrency_key);
                    let prompt_received_at_ms = self.clock.now_ms();
                    let (base_prompt_seq, telemetry_idx, turn) = {
                        let mut st = self.state.lock().unwrap();
                        let base_prompt_seq = st.next_prompt_seq(&thread_id);
                        if !prompt_images.is_empty() {
                            st.received_image_blocks
                                .extend(prompt_images.iter().cloned());
                        }
                        let (turn_index, system_prompt_text) =
                            if let Some(rec) = st.sessions.get(&thread_id) {
                                (
                                    rec.prompt_history.len(),
                                    extract_system_prompt_text(rec.meta.as_ref()),
                                )
                            } else {
                                (
                                    st.prompt_telemetry
                                        .iter()
                                        .filter(|t| t.session_id == thread_id)
                                        .count(),
                                    None,
                                )
                            };
                        let prompt_bytes: usize = prompt_blocks.iter().map(String::len).sum();
                        let system_prompt_bytes = system_prompt_text.as_deref().map_or(0, str::len);
                        let telemetry_idx = st.prompt_telemetry.len();
                        st.prompt_telemetry.push(SimAcpPromptTelemetry {
                            session_id: thread_id.clone(),
                            acp_session_id: thread_id.clone(),
                            thread_id: meta_thread_id.clone(),
                            trigger_message_id: meta_trigger_msg_id.clone(),
                            client_request_key: meta_client_req_key.clone(),
                            prompt_seq: base_prompt_seq,
                            prompt_received_at_ms,
                            completed_at_ms: None,
                            chunk_emitted_at_ms: Vec::new(),
                            turn_index,
                            system_prompt_text,
                            prompt_blocks,
                            prompt_bytes,
                            system_prompt_bytes,
                        });
                        if let Some(rec) = st.sessions.get_mut(&thread_id) {
                            rec.prompt_history.push(prompt_text);
                            rec.image_blocks.extend(prompt_images);
                            if let Some(policy) =
                                params.get("approvalPolicy").and_then(Value::as_str)
                            {
                                rec.current_mode = Some(policy.to_owned());
                            }
                            rec.cancelled = false;
                            rec.last_active_ms = self.clock.now_ms();
                        }
                        let is_merge_queue = st
                            .sessions
                            .get(&thread_id)
                            .is_some_and(|r| r.cwd.ends_with("_merge_queue"));
                        let turn = if st.hold_merge_queue_turns && is_merge_queue {
                            SimAcpScriptedTurn {
                                permission_request: Some(SimAcpPermissionSpec::default()),
                                ..SimAcpScriptedTurn::default()
                            }
                        } else {
                            st.scripted_turns.pop_front().unwrap_or_default()
                        };
                        (base_prompt_seq, telemetry_idx, turn)
                    };

                    let chunk = active_chunk_bytes(&self.failpoints, turn.partial_chunk_bytes);
                    let inject_malformed = turn.inject_malformed_line
                        || self.failpoints.check(FP_ACP_MALFORMED_JSON).is_err();
                    let inject_eof = turn.inject_mid_stream_eof
                        || self.failpoints.check(FP_ACP_MID_STREAM_EOF).is_err();
                    let inject_cancel_race = turn.cancel_race_yields > 0
                        || self.failpoints.check(FP_ACP_CANCEL_RACE).is_err();
                    let perm_spec = turn.permission_request.or_else(|| {
                        (self.failpoints.check(FP_ACP_INTERLEAVE_PERMISSION).is_err())
                            .then(SimAcpPermissionSpec::default)
                    });

                    // Respond immediately to `turn/start` with `inProgress` turn metadata.
                    let start_resp = json!({
                        "jsonrpc": JSONRPC_VERSION,
                        "id": req_id,
                        "result": {
                            "turn": {
                                "id": turn_id,
                                "status": "inProgress",
                            }
                        }
                    });
                    if write_json_line(&mut agent_tx, &start_resp, chunk)
                        .await
                        .is_err()
                    {
                        break;
                    }

                    let mut cancelled = false;
                    let item_id = format!("item-sim-{}", self.id_gen.next_id());
                    let mut active_trigger_msg_id = meta_trigger_msg_id.clone();
                    let mut active_client_req_key = meta_client_req_key.clone();
                    let mut active_prompt_seq = base_prompt_seq;
                    let mut active_is_steer = false;
                    let mut codex_turn_replies: Vec<SimAcpEmittedReply> = Vec::new();
                    let mut inflight_pre_steer_chunk = turn.inflight_pre_steer_chunk;

                    if let Some(first_update) = turn.updates.first() {
                        if let Some(tel) = self
                            .state
                            .lock()
                            .unwrap()
                            .prompt_telemetry
                            .get_mut(telemetry_idx)
                        {
                            tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                        }
                        let mut write_failed = false;
                        for note in codex_notifications_from_update(
                            &thread_id,
                            &turn_id,
                            &item_id,
                            first_update,
                        ) {
                            if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                write_failed = true;
                                break;
                            }
                        }
                        if write_failed {
                            break;
                        }
                        if let Some((kind, text, tool_call_id)) = extract_parent_emitted_part(
                            AcpBackendKind::Codex,
                            &thread_id,
                            first_update,
                        ) {
                            let expected_tool_status = (kind == SimAcpEmittedPartKind::ToolCall)
                                .then(|| extract_tool_status(first_update))
                                .flatten();
                            let expected_tool_output_markers =
                                if kind == SimAcpEmittedPartKind::ToolCall {
                                    extract_tool_output_markers(first_update)
                                } else {
                                    Vec::new()
                                };
                            codex_turn_replies.push(SimAcpEmittedReply {
                                session_id: thread_id.clone(),
                                thread_id: meta_thread_id.clone(),
                                trigger_message_id: active_trigger_msg_id.clone(),
                                client_request_key: active_client_req_key.clone(),
                                prompt_seq: active_prompt_seq,
                                is_steer_reply: active_is_steer,
                                emitted_at_ms: self.clock.now_ms(),
                                kind,
                                text,
                                tool_call_id,
                                expected_tool_status,
                                expected_tool_output_markers,
                                pre_steer_inflight: false,
                                steer_trigger_message_id: None,
                                steer_client_request_key: None,
                                unsolicited: false,
                                tainted: false,
                                conn_crashed: false,
                            });
                        }
                    }

                    if inject_eof {
                        break;
                    }

                    if inject_malformed
                        && write_wire_bytes(&mut agent_tx, b"{malformed-codex-json-line\n", chunk)
                            .await
                            .is_err()
                    {
                        break;
                    }

                    if inject_cancel_race {
                        let yields = turn.cancel_race_yields.max(4);
                        for _ in 0..yields {
                            tokio::task::yield_now().await;
                            while let Ok(next_msg) = inbound_rx.try_recv() {
                                if is_codex_interrupt_for(&next_msg, &thread_id) {
                                    cancelled = true;
                                    record_cancel(&self.state, &thread_id, self.clock.now_ms());
                                    if let Some(int_id) = next_msg.get("id") {
                                        let _ = write_json_line(
                                        &mut agent_tx,
                                        &json!({ "jsonrpc": JSONRPC_VERSION, "id": int_id, "result": {} }),
                                        chunk,
                                    )
                                    .await;
                                    }
                                } else {
                                    record_codex_approval_response(&next_msg, &self.state);
                                }
                            }
                            if cancelled {
                                break;
                            }
                        }
                    }

                    if !cancelled && let Some(perm) = perm_spec {
                        let perm_id =
                            AcpJsonRpcId::String(format!("codex-perm-{}", self.id_gen.next_id()));
                        let cmd = perm
                            .tool_call
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Run workspace command");
                        let perm_req = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": perm_id,
                            "method": "item/commandExecution/requestApproval",
                            "params": {
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "itemId": perm.tool_call.get("toolCallId").and_then(Value::as_str).unwrap_or("tc-codex-1"),
                                "command": cmd,
                            }
                        });
                        if write_json_line(&mut agent_tx, &perm_req, chunk)
                            .await
                            .is_err()
                        {
                            break;
                        }

                        loop {
                            let Some(next_msg) = inbound_rx.recv().await else {
                                reader_task.abort();
                                return;
                            };
                            if is_codex_interrupt_for(&next_msg, &thread_id) {
                                cancelled = true;
                                record_cancel(&self.state, &thread_id, self.clock.now_ms());
                                if let Some(int_id) = next_msg.get("id") {
                                    let _ = write_json_line(
                                    &mut agent_tx,
                                    &json!({ "jsonrpc": JSONRPC_VERSION, "id": int_id, "result": {} }),
                                    chunk,
                                )
                                .await;
                                }
                                break;
                            }
                            if let Some((resp_id, outcome)) =
                                record_codex_approval_response(&next_msg, &self.state)
                                && resp_id == perm_id
                            {
                                if matches!(outcome.outcome, AcpPermissionOutcome::Cancelled) {
                                    cancelled = true;
                                }
                                break;
                            }
                        }
                    }

                    if !cancelled {
                        for update in turn.updates.iter().skip(1) {
                            if turn.inter_chunk_delay_ms > 0 {
                                let sleep = tokio::time::sleep(std::time::Duration::from_millis(
                                    turn.inter_chunk_delay_ms,
                                ));
                                tokio::pin!(sleep);
                                loop {
                                    tokio::select! {
                                        biased;
                                        maybe_msg = inbound_rx.recv() => {
                                            let Some(next_msg) = maybe_msg else {
                                                reader_task.abort();
                                                return;
                                            };
                                            if is_codex_interrupt_for(&next_msg, &thread_id) {
                                                cancelled = true;
                                                record_cancel(&self.state, &thread_id, self.clock.now_ms());
                                                if let Some(int_id) = next_msg.get("id") {
                                                    let _ = write_json_line(
                                                        &mut agent_tx,
                                                        &json!({ "jsonrpc": JSONRPC_VERSION, "id": int_id, "result": {} }),
                                                        chunk,
                                                    )
                                                    .await;
                                                }
                                                break;
                                            }
                                            if next_msg.get("method").and_then(Value::as_str) == Some("turn/steer") {
                                                let steer_params = next_msg.get("params").cloned().unwrap_or_else(|| json!({}));
                                                let steer_tid = steer_params
                                                    .get("threadId")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default()
                                                    .to_owned();
                                                let expected_tid = steer_params
                                                    .get("expectedTurnId")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default()
                                                    .to_owned();
                                                let steer_text = extract_codex_prompt_blocks(&steer_params).join("\n");
                                                let (steer_meta_tid, steer_meta_trig, meta_req_key) =
                                                    extract_canban_meta(&steer_params);
                                                if let Some(inflight_text) = take_inflight_pre_steer_text(
                                                    &mut inflight_pre_steer_chunk,
                                                    &self.failpoints,
                                                    active_prompt_seq,
                                                ) {
                                                    let inflight_delta = json!({
                                                        "jsonrpc": JSONRPC_VERSION,
                                                        "method": "item/agentMessage/delta",
                                                        "params": {
                                                            "threadId": thread_id,
                                                            "turnId": turn_id,
                                                            "itemId": item_id,
                                                            "delta": inflight_text,
                                                        }
                                                    });
                                                    if write_json_line(&mut agent_tx, &inflight_delta, chunk)
                                                        .await
                                                        .is_ok()
                                                    {
                                                        let emitted_at = self.clock.now_ms();
                                                        if let Some(tel) = self.state
                                                            .lock()
                                                            .unwrap()
                                                            .prompt_telemetry
                                                            .get_mut(telemetry_idx)
                                                        {
                                                            tel.chunk_emitted_at_ms.push(emitted_at);
                                                        }
                                                        codex_turn_replies.push(SimAcpEmittedReply {
                                                            session_id: thread_id.clone(),
                                                            thread_id: meta_thread_id.clone(),
                                                            trigger_message_id: active_trigger_msg_id.clone(),
                                                            client_request_key: active_client_req_key.clone(),
                                                            prompt_seq: active_prompt_seq,
                                                            is_steer_reply: active_is_steer,
                                                            emitted_at_ms: emitted_at,
                                                            kind: SimAcpEmittedPartKind::Text,
                                                            text: inflight_text,
                                                            tool_call_id: None,
                                                            expected_tool_status: None,
                                                            expected_tool_output_markers: Vec::new(),
                                                            pre_steer_inflight: true,
                                                            steer_trigger_message_id: steer_meta_trig.clone(),
                                                            steer_client_request_key: meta_req_key.clone(),
                                                            unsolicited: false,
                                                            tainted: false,
                                                            conn_crashed: false,
                                                        });
                                                    }
                                                }
                                                let reject_steer = self.failpoints.check(FP_ACP_NATIVE_STEER_REJECT).is_err();
                                                if !reject_steer && steer_tid == thread_id && expected_tid == turn_id {
                                                    let steer_prompt_seq = {
                                                        let mut st = self.state.lock().unwrap();
                                                        st.native_steer_count += 1;
                                                        st.steer_telemetry.push(SimAcpSteerTelemetry {
                                                            child_session_id: steer_tid.clone(),
                                                            expected_turn_id: expected_tid.clone(),
                                                            client_request_key: meta_req_key.clone(),
                                                            text: steer_text.clone(),
                                                            received_at_ms: self.clock.now_ms(),
                                                        });
                                                        st.next_prompt_seq(&thread_id)
                                                    };
                                                    active_trigger_msg_id = steer_meta_trig;
                                                    active_client_req_key = meta_req_key;
                                                    active_prompt_seq = steer_prompt_seq;
                                                    active_is_steer = true;
                                                    if let Some(steer_id) = next_msg.get("id") {
                                                        let _ = write_json_line(
                                                            &mut agent_tx,
                                                            &json!({
                                                                "jsonrpc": JSONRPC_VERSION,
                                                                "id": steer_id,
                                                                "result": { "turnId": turn_id }
                                                            }),
                                                            chunk,
                                                        )
                                                        .await;
                                                    }
                                                    let steered_chunk = format!(" [steered: {steer_text}]");
                                                    let steer_delta = json!({
                                                        "jsonrpc": JSONRPC_VERSION,
                                                        "method": "item/agentMessage/delta",
                                                        "params": {
                                                            "threadId": thread_id,
                                                            "turnId": turn_id,
                                                            "itemId": item_id,
                                                            "delta": steered_chunk,
                                                        }
                                                    });
                                                    if write_json_line(&mut agent_tx, &steer_delta, chunk).await.is_ok() {
                                                        codex_turn_replies.push(SimAcpEmittedReply {
                                                            session_id: thread_id.clone(),
                                                            thread_id: steer_meta_tid.or_else(|| meta_thread_id.clone()),
                                                            trigger_message_id: active_trigger_msg_id.clone(),
                                                            client_request_key: active_client_req_key.clone(),
                                                            prompt_seq: active_prompt_seq,
                                                            is_steer_reply: true,
                                                            emitted_at_ms: self.clock.now_ms(),
                                                            kind: SimAcpEmittedPartKind::Text,
                                                            text: steered_chunk,
                                                            tool_call_id: None,
                                                            expected_tool_status: None,
                                                            expected_tool_output_markers: Vec::new(),
                                                            pre_steer_inflight: false,
                                                            steer_trigger_message_id: None,
                                                            steer_client_request_key: None,
                                                            unsolicited: false,
                                                            tainted: false,
                                                            conn_crashed: false,
                                                        });
                                                    }
                                                } else if let Some(steer_id) = next_msg.get("id") {
                                                    let _ = write_json_line(
                                                        &mut agent_tx,
                                                        &json!({
                                                            "jsonrpc": JSONRPC_VERSION,
                                                            "id": steer_id,
                                                            "error": {
                                                                "code": -32002,
                                                                "message": "ActiveTurnNotSteerable"
                                                            }
                                                        }),
                                                        chunk,
                                                    )
                                                    .await;
                                                }
                                                continue;
                                            }
                                            record_codex_approval_response(&next_msg, &self.state);
                                        }
                                        () = &mut sleep => {
                                            break;
                                        }
                                    }
                                }
                                if cancelled {
                                    break;
                                }
                            }
                            if let Some(tel) = self
                                .state
                                .lock()
                                .unwrap()
                                .prompt_telemetry
                                .get_mut(telemetry_idx)
                            {
                                tel.chunk_emitted_at_ms.push(self.clock.now_ms());
                            }
                            for note in codex_notifications_from_update(
                                &thread_id, &turn_id, &item_id, update,
                            ) {
                                if write_json_line(&mut agent_tx, &note, chunk).await.is_err() {
                                    reader_task.abort();
                                    return;
                                }
                            }
                            if update.get("sessionUpdate").and_then(Value::as_str)
                                == Some("tool_call_update")
                            {
                                if let Some(call_id) = update
                                    .get("toolCallId")
                                    .or_else(|| update.get("tool_call_id"))
                                    .or_else(|| update.get("id"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    && let Some(existing) =
                                        codex_turn_replies.iter_mut().rev().find(|r| {
                                            r.kind == SimAcpEmittedPartKind::ToolCall
                                                && r.tool_call_id.as_deref() == Some(call_id)
                                        })
                                {
                                    if let Some(status) = extract_tool_status(update) {
                                        existing.expected_tool_status = Some(status);
                                    }
                                    for marker in extract_tool_output_markers(update) {
                                        push_unique_marker(
                                            &mut existing.expected_tool_output_markers,
                                            &marker,
                                        );
                                    }
                                }
                            } else if let Some((kind, text, tool_call_id)) =
                                extract_parent_emitted_part(
                                    AcpBackendKind::Codex,
                                    &thread_id,
                                    update,
                                )
                            {
                                let expected_tool_status = (kind
                                    == SimAcpEmittedPartKind::ToolCall)
                                    .then(|| extract_tool_status(update))
                                    .flatten();
                                let expected_tool_output_markers =
                                    if kind == SimAcpEmittedPartKind::ToolCall {
                                        extract_tool_output_markers(update)
                                    } else {
                                        Vec::new()
                                    };
                                codex_turn_replies.push(SimAcpEmittedReply {
                                    session_id: thread_id.clone(),
                                    thread_id: meta_thread_id.clone(),
                                    trigger_message_id: active_trigger_msg_id.clone(),
                                    client_request_key: active_client_req_key.clone(),
                                    prompt_seq: active_prompt_seq,
                                    is_steer_reply: active_is_steer,
                                    emitted_at_ms: self.clock.now_ms(),
                                    kind,
                                    text,
                                    tool_call_id,
                                    expected_tool_status,
                                    expected_tool_output_markers,
                                    pre_steer_inflight: false,
                                    steer_trigger_message_id: None,
                                    steer_client_request_key: None,
                                    unsolicited: false,
                                    tainted: false,
                                    conn_crashed: false,
                                });
                            }
                        }
                    }

                    if cancelled && turn.cancel_settle_delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            turn.cancel_settle_delay_ms,
                        ))
                        .await;
                    }

                    if let Some(tel) = self
                        .state
                        .lock()
                        .unwrap()
                        .prompt_telemetry
                        .get_mut(telemetry_idx)
                    {
                        tel.completed_at_ms = Some(self.clock.now_ms());
                    }
                    let is_cancelled_codex_turn =
                        cancelled || turn.stop_reason.eq_ignore_ascii_case("cancelled");
                    let status = if is_cancelled_codex_turn {
                        "interrupted"
                    } else {
                        "completed"
                    };
                    let mut emitted_codex_token_usage = false;
                    for token_usage_payload in &turn.codex_token_usage_steps {
                        let notif = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "method": "thread/tokenUsage/updated",
                            "params": {
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "tokenUsage": token_usage_payload,
                            }
                        });
                        if write_json_line(&mut agent_tx, &notif, chunk).await.is_err() {
                            break;
                        }
                        emitted_codex_token_usage = true;
                    }
                    let mut turn_obj = json!({
                        "id": turn_id,
                        "status": status,
                    });
                    if !emitted_codex_token_usage {
                        turn_obj["usage"] = turn
                            .usage
                            .unwrap_or_else(|| json!({ "inputTokens": 42, "outputTokens": 18 }));
                    }
                    let completed = json!({
                        "jsonrpc": JSONRPC_VERSION,
                        "method": "turn/completed",
                        "params": {
                            "threadId": thread_id,
                            "turn": turn_obj,
                        }
                    });
                    if write_json_line(&mut agent_tx, &completed, chunk)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if !codex_turn_replies.is_empty() {
                        let mut st = self.state.lock().unwrap();
                        let conn_tainted = st.tainted_connections.contains(&connection_id);
                        for mut reply in codex_turn_replies {
                            if is_cancelled_codex_turn && !reply.pre_steer_inflight {
                                continue;
                            }
                            reply.tainted = conn_tainted || is_cancelled_codex_turn;
                            reply.conn_crashed = conn_tainted;
                            st.emitted_parent_replies.push(reply);
                        }
                    }
                }
                other => {
                    if let Some(req_id) = id {
                        let chunk = active_chunk_bytes(&self.failpoints, None);
                        let err = json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": req_id,
                            "error": {
                                "code": -32601,
                                "message": format!("method '{other}' not found in SimAcpTransport (codex app-server)")
                            }
                        });
                        if write_json_line(&mut agent_tx, &err, chunk).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }

        reader_task.abort();
    }
}

fn codex_notifications_from_update(
    thread_id: &str,
    turn_id: &str,
    default_item_id: &str,
    update: &Value,
) -> Vec<Value> {
    // Allow scenarios to inject authentic raw Codex v0.174 JSON-RPC notifications verbatim.
    if let Some(raw_notif) = update.get("codexNotification") {
        let Some(method) = raw_notif.get("method").and_then(Value::as_str) else {
            return Vec::new();
        };
        let mut params = raw_notif
            .get("params")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = params.as_object_mut() {
            if method.starts_with("item/") || method.starts_with("turn/") {
                obj.entry("threadId")
                    .or_insert_with(|| Value::String(thread_id.to_owned()));
                obj.entry("turnId")
                    .or_insert_with(|| Value::String(turn_id.to_owned()));
            }
            if method == "thread/started"
                && let Some(thread_obj) = obj.get_mut("thread").and_then(Value::as_object_mut)
            {
                if thread_obj
                    .get("parentThreadId")
                    .and_then(Value::as_str)
                    .is_some_and(str::is_empty)
                {
                    thread_obj.insert(
                        "parentThreadId".to_owned(),
                        Value::String(thread_id.to_owned()),
                    );
                }
                if let Some(spawn_obj) = thread_obj
                    .get_mut("source")
                    .and_then(|s| s.get_mut("subAgent"))
                    .and_then(|sa| sa.get_mut("thread_spawn"))
                    .and_then(Value::as_object_mut)
                    && spawn_obj
                        .get("parent_thread_id")
                        .and_then(Value::as_str)
                        .is_some_and(str::is_empty)
                {
                    spawn_obj.insert(
                        "parent_thread_id".to_owned(),
                        Value::String(thread_id.to_owned()),
                    );
                }
            }
            if let Some(item_obj) = obj.get_mut("item").and_then(Value::as_object_mut)
                && item_obj.get("type").and_then(Value::as_str) == Some("collabAgentToolCall")
            {
                item_obj
                    .entry("senderThreadId")
                    .or_insert_with(|| Value::String(thread_id.to_owned()));
            }
        }
        return vec![json!({
            "jsonrpc": JSONRPC_VERSION,
            "method": method,
            "params": params,
        })];
    }

    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            let Some(delta) = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))
            else {
                return Vec::new();
            };
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/agentMessage/delta",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "itemId": default_item_id,
                    "delta": delta,
                }
            })]
        }
        "agent_thought_chunk" => {
            let Some(delta) = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))
            else {
                return Vec::new();
            };
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/reasoning/summaryTextDelta",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "itemId": format!("{default_item_id}-reason"),
                    "delta": delta,
                }
            })]
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or(default_item_id);
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Run command");
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/started",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "item": {
                        "type": "commandExecution",
                        "id": call_id,
                        "command": title,
                    }
                }
            })]
        }
        "tool_call_update" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or(default_item_id);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let output = update
                .get("output")
                .or_else(|| update.get("rawOutput"))
                .cloned()
                .unwrap_or(Value::Null);
            vec![json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/completed",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "item": {
                        "type": "commandExecution",
                        "id": call_id,
                        "status": status,
                        "aggregatedOutput": output,
                    }
                }
            })]
        }
        "subagent_update" => {
            let subagent_id = update
                .get("agentThreadId")
                .or_else(|| update.get("subagentId"))
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or(default_item_id);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running");
            let is_terminal = matches!(
                status,
                "completed" | "done" | "failed" | "error" | "cancelled" | "canceled"
            );
            let agent_status = match status {
                "pending_init" | "pendingInit" => "pendingInit",
                "completed" | "done" => "completed",
                "failed" | "error" => "errored",
                "cancelled" | "canceled" => "interrupted",
                _ => "running",
            };
            let tool = if is_terminal {
                "wait"
            } else if update.get("latestActivity").is_some() && update.get("task").is_none() {
                "sendInput"
            } else {
                "spawnAgent"
            };
            let agent_message = if is_terminal {
                update
                    .get("summary")
                    .or_else(|| update.get("error"))
                    .and_then(Value::as_str)
            } else {
                update.get("latestActivity").and_then(Value::as_str)
            };
            let mut agent_state = json!({ "status": agent_status });
            if let Some(msg) = agent_message {
                agent_state["message"] = Value::String(msg.to_owned());
            }
            let mut out = Vec::new();
            // Emit real Codex v0.174 `thread/started` carrying `source.subAgent.thread_spawn`
            // on initial spawn (never placing a fictional `source` field on `collabAgentToolCall`).
            if tool == "spawnAgent"
                && let Some(role) = update.get("role").and_then(Value::as_str)
            {
                out.push(json!({
                    "jsonrpc": JSONRPC_VERSION,
                    "method": "thread/started",
                    "params": {
                        "thread": {
                            "id": subagent_id,
                            "parentThreadId": thread_id,
                            "agentRole": role,
                            "model": update.get("model").cloned().unwrap_or(Value::Null),
                            "status": { "type": "active", "activeFlags": [] },
                            "source": {
                                "subAgent": {
                                    "thread_spawn": {
                                        "parent_thread_id": thread_id,
                                        "depth": 1,
                                        "agent_role": role,
                                    }
                                }
                            }
                        }
                    }
                }));
            }
            let mut item = json!({
                "type": "collabAgentToolCall",
                "id": format!("call-{tool}-{subagent_id}"),
                "tool": tool,
                "status": "completed",
                "senderThreadId": thread_id,
                "receiverThreadIds": [subagent_id],
                "agentsStates": {
                    subagent_id: agent_state,
                },
            });
            if let Some(model) = update.get("model") {
                item["model"] = model.clone();
            }
            if let Some(task) = update.get("task") {
                item["prompt"] = task.clone();
            }
            out.push(json!({
                "jsonrpc": JSONRPC_VERSION,
                "method": "item/completed",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "item": item,
                }
            }));
            out
        }
        _ => Vec::new(),
    }
}

fn extract_codex_mcp_servers(params: &Value) -> Vec<AcpMcpServerConfig> {
    let Some(map) = params
        .get("config")
        .and_then(|c| c.get("mcp_servers"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    map.iter()
        .map(|(name, cfg)| {
            let command = cfg
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let args = cfg
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let env = cfg
                .get("env")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            Some(AcpMcpServerEnv {
                                name: k.clone(),
                                value: v.as_str()?.to_owned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            AcpMcpServerConfig {
                name: name.clone(),
                command,
                args,
                env,
            }
        })
        .collect()
}

fn extract_codex_prompt_blocks(params: &Value) -> Vec<String> {
    params
        .get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_codex_prompt_images(params: &Value) -> Vec<(String, String)> {
    params
        .get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                .filter_map(|b| {
                    let url = b.get("url").and_then(Value::as_str)?;
                    let rest = url.strip_prefix("data:")?;
                    let (mime, data) = rest.split_once(";base64,")?;
                    Some((mime.to_owned(), data.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_codex_interrupt_for(msg: &Value, thread_id: &str) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("turn/interrupt")
        && msg
            .get("params")
            .and_then(|p| p.get("threadId"))
            .and_then(Value::as_str)
            == Some(thread_id)
}

fn record_codex_approval_response(
    msg: &Value,
    state: &Arc<Mutex<SimAcpState>>,
) -> Option<(AcpJsonRpcId, AcpPermissionResponse)> {
    let id_val = msg.get("id")?.clone();
    let decision = msg.get("result")?.get("decision")?.as_str()?;
    let req_id: AcpJsonRpcId = serde_json::from_value(id_val).ok()?;
    let resp = match decision {
        "cancel" => AcpPermissionResponse::cancelled(),
        "decline" => AcpPermissionResponse::selected("reject_once"),
        "acceptForSession" => AcpPermissionResponse::selected("allow_always"),
        _ => AcpPermissionResponse::selected("allow_once"),
    };
    state
        .lock()
        .unwrap()
        .received_permission_responses
        .push((req_id.clone(), resp.clone()));
    Some((req_id, resp))
}

fn build_session_update_note(session_id: &str, update: &Value) -> Value {
    let mut params = json!({
        "sessionId": session_id,
        "update": update,
    });
    if let Some(meta) = update.get("_meta").filter(|v| !v.is_null()) {
        params["_meta"] = meta.clone();
    }
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": "session/update",
        "params": params,
    })
}

fn frame_tool_call_id(update: &Value) -> Option<String> {
    update
        .get("toolCallId")
        .or_else(|| update.get("tool_call_id"))
        .or_else(|| update.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_frame_parent_correlation(update: &Value) -> Option<String> {
    canban_acp::extract_parent_correlation(update, update.get("_meta"))
}

fn find_first_parent_child_pair(updates: &[Value]) -> Option<(usize, usize)> {
    for (child_idx, child) in updates.iter().enumerate() {
        let Some(parent_id) = extract_frame_parent_correlation(child) else {
            continue;
        };
        if let Some(parent_idx) = updates[..child_idx]
            .iter()
            .position(|u| frame_tool_call_id(u).as_deref() == Some(parent_id.as_str()))
        {
            return Some((parent_idx, child_idx));
        }
    }
    None
}

fn is_subagent_like_frame(update: &Value) -> bool {
    let su = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    if su != "tool_call" && su != "tool_call_update" {
        return false;
    }
    if update
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|k| k.eq_ignore_ascii_case("subagent"))
    {
        return true;
    }
    let name = update
        .get("_meta")
        .and_then(|m| m.get("claudeCode").or_else(|| m.get("claude_code")))
        .and_then(|cc| cc.get("toolName").or_else(|| cc.get("tool_name")))
        .and_then(Value::as_str)
        .or_else(|| {
            update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
        });
    name.is_some_and(canban_acp::is_subagent_tool_name)
}

fn has_subagent_tool_frames(updates: &[Value]) -> bool {
    updates.iter().any(is_subagent_like_frame)
}

fn first_subagent_tool_call_id(updates: &[Value]) -> Option<String> {
    updates
        .iter()
        .find(|u| is_subagent_like_frame(u))
        .and_then(frame_tool_call_id)
}

fn inject_duplicate_and_out_of_order_frames(updates: &mut Vec<Value>) {
    let first_parent_running = updates
        .iter()
        .find(|u| {
            is_subagent_like_frame(u)
                && u.get("status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| !canban_acp::AgentRunStatus::from_str_lossy(s).is_terminal())
        })
        .cloned();
    let first_child_running = updates
        .iter()
        .find(|u| {
            extract_frame_parent_correlation(u).is_some()
                && !is_subagent_like_frame(u)
                && u.get("status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| !canban_acp::AgentRunStatus::from_str_lossy(s).is_terminal())
        })
        .cloned();
    let last_completed = updates
        .iter()
        .rev()
        .find(|u| {
            u.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| canban_acp::AgentRunStatus::from_str_lossy(s).is_terminal())
        })
        .cloned();

    // Duplicate a terminal completion frame, then replay stale early `running` frames out of order.
    if let Some(done) = last_completed {
        updates.push(done);
    }
    if let Some(child_run) = first_child_running {
        updates.push(child_run.clone());
        updates.push(child_run);
    }
    if let Some(parent_run) = first_parent_running {
        updates.push(parent_run);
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
fn extract_canban_meta(params: &Value) -> (Option<String>, Option<String>, Option<String>) {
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
struct ActivePromptGuard {
    state: Arc<Mutex<SimAcpState>>,
    key: String,
}

impl ActivePromptGuard {
    fn enter(state: Arc<Mutex<SimAcpState>>, key: String) -> Self {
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
