//! Deterministic fake [`WebPushTransport`] for DST scenarios and swarm chaos.
//!
//! Records every outgoing [`WebPushHttpRequest`] in deterministic order and returns
//! scripted per-endpoint or global [`WebPushSendOutcome`] values without performing
//! real network I/O.
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use canban_app_server::{WebPushHttpRequest, WebPushSendOutcome, WebPushTransport};

/// Uncompressed NIST P-256 generator point `G` (`0x04 || Gx || Gy`, 65 bytes), base64url no-pad.
/// Guaranteed to be a valid point on the P-256 curve for RFC 8291 ECDH encryption.
pub const TEST_P256DH_B64: &str =
    "BGsX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU";

/// Valid 16-byte Web Push authentication secret (`1..=16`), base64url no-pad.
pub const TEST_AUTH_B64: &str = "AQIDBAUGBwgJCgsMDQ4PEA";

/// Deterministic record of a single outgoing Web Push HTTP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedWebPushRequest {
    pub endpoint: String,
    pub headers: Vec<(String, String)>,
    pub ciphertext_len: usize,
    pub outcome: WebPushSendOutcome,
}

impl RecordedWebPushRequest {
    /// Looks up a request header by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct SimWebPushState {
    recorded: Vec<RecordedWebPushRequest>,
    per_endpoint_outcomes: BTreeMap<String, VecDeque<WebPushSendOutcome>>,
    global_outcomes: VecDeque<WebPushSendOutcome>,
    default_outcome: WebPushSendOutcome,
}

impl Default for SimWebPushState {
    fn default() -> Self {
        Self {
            recorded: Vec::new(),
            per_endpoint_outcomes: BTreeMap::new(),
            global_outcomes: VecDeque::new(),
            default_outcome: WebPushSendOutcome::Delivered,
        }
    }
}

/// Deterministic in-memory [`WebPushTransport`] injected into every simulated [`AppServer`].
#[derive(Default)]
pub struct SimWebPushTransport {
    state: Mutex<SimWebPushState>,
}

impl SimWebPushTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a scripted outcome for the next delivery targeting `endpoint` (FIFO).
    pub fn queue_outcome_for(&self, endpoint: impl Into<String>, outcome: WebPushSendOutcome) {
        self.state
            .lock()
            .unwrap()
            .per_endpoint_outcomes
            .entry(endpoint.into())
            .or_default()
            .push_back(outcome);
    }

    /// Queues multiple scripted outcomes for `endpoint` in FIFO order.
    pub fn queue_outcomes_for(
        &self,
        endpoint: impl Into<String>,
        outcomes: impl IntoIterator<Item = WebPushSendOutcome>,
    ) {
        let mut guard = self.state.lock().unwrap();
        let queue = guard
            .per_endpoint_outcomes
            .entry(endpoint.into())
            .or_default();
        queue.extend(outcomes);
    }

    /// Queues a global scripted outcome used when no per-endpoint outcome is queued (FIFO).
    pub fn queue_outcome(&self, outcome: WebPushSendOutcome) {
        self.state
            .lock()
            .unwrap()
            .global_outcomes
            .push_back(outcome);
    }

    /// Sets the fallback outcome when no scripted outcome is queued.
    pub fn set_default_outcome(&self, outcome: WebPushSendOutcome) {
        self.state.lock().unwrap().default_outcome = outcome;
    }

    /// Returns a snapshot of all recorded outgoing requests in deterministic order.
    pub fn recorded(&self) -> Vec<RecordedWebPushRequest> {
        self.state.lock().unwrap().recorded.clone()
    }

    /// Returns recorded outgoing requests targeting `endpoint` in deterministic order.
    pub fn recorded_for(&self, endpoint: &str) -> Vec<RecordedWebPushRequest> {
        self.state
            .lock()
            .unwrap()
            .recorded
            .iter()
            .filter(|r| r.endpoint == endpoint)
            .cloned()
            .collect()
    }

    /// Clears recorded requests while preserving queued outcomes.
    pub fn clear_recorded(&self) {
        self.state.lock().unwrap().recorded.clear();
    }

    /// Clears recorded requests and queued outcomes, restoring `Delivered` as default.
    pub fn reset(&self) {
        *self.state.lock().unwrap() = SimWebPushState::default();
    }
}

impl WebPushTransport for SimWebPushTransport {
    fn send(&self, req: WebPushHttpRequest) -> WebPushSendOutcome {
        let mut guard = self.state.lock().unwrap();
        let outcome = guard
            .per_endpoint_outcomes
            .get_mut(&req.endpoint)
            .and_then(VecDeque::pop_front)
            .or_else(|| guard.global_outcomes.pop_front())
            .unwrap_or_else(|| guard.default_outcome.clone());
        guard.recorded.push(RecordedWebPushRequest {
            endpoint: req.endpoint,
            headers: req.headers,
            ciphertext_len: req.body.len(),
            outcome: outcome.clone(),
        });
        outcome
    }
}
