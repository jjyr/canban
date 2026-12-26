//! Small invalidation cursors & broadcast push events; full state is built only for a changed cursor.
use super::*;

#[derive(Clone, Debug)]
pub enum PushEvent {
    StateChanged {
        seq: u64,
        topic: &'static str,
        card_id: Option<String>,
        github_revision: u64,
    },
    UpdateChanged {
        seq: u64,
        state: Value,
    },
    UtilitiesChanged {
        seq: u64,
        state: Value,
    },
    UsageChanged {
        seq: u64,
        state: Value,
    },
    HerdrInstall {
        seq: u64,
        state: Value,
    },
    ChatDelta {
        seq: u64,
        thread_id: String,
        patch: Option<Value>,
        message: Option<Value>,
    },
    OrchestrationDelta {
        seq: u64,
        thread_id: String,
        swarm_id: Option<String>,
        run_id: Option<String>,
        board_head_seq: Option<u64>,
    },
    WebSessionRevoked {
        seq: u64,
        session_id: String,
    },
}

/// Owns monotonic state cursors, broadcast push event sequencing, and local change listeners.
/// All internal counters and broadcast channels are private so every emitted [`PushEvent`]
/// is guaranteed to receive a strictly increasing `seq`.
pub(crate) struct RevisionBus {
    state_instance: String,
    db_changes: Arc<AtomicU64>,
    state_revision: Arc<AtomicU64>,
    observed_at: Arc<AtomicU64>,
    push_seq: Arc<AtomicU64>,
    push_tx: tokio::sync::broadcast::Sender<PushEvent>,
    listeners: Arc<Mutex<Vec<mpsc::Sender<AppEvent>>>>,
}

impl RevisionBus {
    pub(crate) fn new(state_instance: String, initial_changes: u64) -> Self {
        let (push_tx, _) = tokio::sync::broadcast::channel(2048);
        Self {
            state_instance,
            db_changes: Arc::new(AtomicU64::new(initial_changes)),
            state_revision: Arc::new(AtomicU64::new(0)),
            observed_at: Arc::new(AtomicU64::new(0)),
            push_seq: Arc::new(AtomicU64::new(0)),
            push_tx,
            listeners: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn install_store_commit_hook(
        &self,
        store: &mut Store,
        github_revision: Arc<AtomicU64>,
    ) {
        let hook_changes = self.db_changes.clone();
        let hook_push_seq = self.push_seq.clone();
        let hook_push_tx = self.push_tx.clone();
        let hook_listeners = self.listeners.clone();
        store.set_on_commit(move |after, topic| {
            hook_changes.store(after, Ordering::SeqCst);
            let seq = hook_push_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = hook_push_tx.send(PushEvent::StateChanged {
                seq,
                topic,
                card_id: None,
                github_revision: github_revision.load(Ordering::SeqCst),
            });
            let event = AppEvent::Changed {
                topic,
                card_id: None,
            };
            hook_listeners
                .lock()
                .unwrap()
                .retain(|tx| tx.send(event.clone()).is_ok());
        });
    }

    pub(crate) fn usage_push_callback(&self) -> impl Fn(Value) + Send + Sync + 'static {
        let push_seq = self.push_seq.clone();
        let push_tx = self.push_tx.clone();
        move |state| {
            let seq = push_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = push_tx.send(PushEvent::UsageChanged { seq, state });
        }
    }

    #[inline]
    pub(crate) fn next_push_seq(&self) -> u64 {
        self.push_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    #[inline]
    pub(crate) fn send_push(&self, make_event: impl FnOnce(u64) -> PushEvent) {
        let seq = self.next_push_seq();
        let _ = self.push_tx.send(make_event(seq));
    }

    pub(crate) fn has_push_subscribers(&self) -> bool {
        self.push_tx.receiver_count() > 0
    }

    pub(crate) fn publish_state_change(
        &self,
        topic: &'static str,
        card: Option<String>,
        state_changed: bool,
        github_revision: u64,
    ) {
        if state_changed {
            self.state_revision.fetch_add(1, Ordering::SeqCst);
        }
        self.send_push(|seq| PushEvent::StateChanged {
            seq,
            topic,
            card_id: card.clone(),
            github_revision,
        });
        let event = AppEvent::Changed {
            topic,
            card_id: card,
        };
        self.listeners
            .lock()
            .unwrap()
            .retain(|tx| tx.send(event.clone()).is_ok());
    }

    pub(crate) fn subscribe_events(&self) -> mpsc::Receiver<AppEvent> {
        let (tx, rx) = mpsc::channel();
        self.listeners.lock().unwrap().push(tx);
        rx
    }

    pub(crate) fn subscribe_push(&self) -> tokio::sync::broadcast::Receiver<PushEvent> {
        self.push_tx.subscribe()
    }

    pub(crate) fn db_changes(&self) -> u64 {
        self.db_changes.load(Ordering::SeqCst)
    }

    pub(crate) fn set_db_changes(&self, changes: u64) {
        self.db_changes.store(changes, Ordering::SeqCst);
    }

    pub(crate) fn state_revision(&self) -> u64 {
        self.state_revision.load(Ordering::SeqCst)
    }

    pub(crate) fn bump_state_revision(&self) -> u64 {
        self.state_revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn observed_at(&self) -> u64 {
        self.observed_at.load(Ordering::SeqCst)
    }

    pub(crate) fn set_observed_at(&self, ts: u64) {
        self.observed_at.store(ts, Ordering::SeqCst);
    }

    pub(crate) fn cursor_value(&self, server_id: &str, db_changes: u64, observed_at: u64) -> Value {
        json!([
            server_id,
            self.state_instance,
            db_changes,
            self.state_revision.load(Ordering::SeqCst),
            observed_at
        ])
    }
}

impl AppServer {
    pub(crate) fn fast_state_cursor(&self) -> Value {
        self.revisions.cursor_value(
            &self.transport.identity,
            self.revisions.db_changes(),
            self.revisions.observed_at(),
        )
    }

    pub(crate) fn state_cursor(&self) -> Value {
        // total_changes catches writes from internal workers as well as public mutations.
        // Rolled-back/no-op writes may invalidate conservatively, never hide a change.
        let changes = self.store.lock().unwrap().db().conn.total_changes();
        self.revisions.set_db_changes(changes);
        let observed_at = self.inventory.lock().unwrap().last_at;
        self.revisions.set_observed_at(observed_at);
        self.revisions
            .cursor_value(&self.transport.identity, changes, observed_at)
    }

    pub(super) fn state_response(&self, p: &Value) -> Result<Value> {
        self.sim.record_app_state_call();
        let revision = self.state_cursor();
        let mobile_view = p["view"].as_str() == Some("mobile");
        let if_none_match = p["if_none_match"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let after_matches = !p["after"].is_null() && p["after"] == revision;
        let changed = !after_matches;
        let github_revision = self.github_state.revision();

        let mut response = json!({
            "revision": revision,
            "changed": changed,
            "server_id": self.transport.identity,
            "github_revision": github_revision,
        });
        if !changed {
            if if_none_match.is_some() {
                response["unchanged"] = json!(true);
                response["state_cursor"] = json!(self.revisions.state_revision());
            }
            response["home"] = json!(self.home);
            return Ok(response);
        }
        // The cursor precedes the read. A concurrent write can cause one extra
        // refresh, but an old snapshot can never acknowledge a newer commit.
        let mut snapshot = self.snapshot()?;
        let config = self.config();
        if mobile_view {
            snapshot.strip_for_mobile();
        }
        snapshot.state_hash = None;
        let snap_bytes = serde_json::to_vec(&snapshot)?;
        let cfg_bytes = serde_json::to_vec(&config)?;
        let hash = sha256_hex_parts(&[&snap_bytes, b"\0", &cfg_bytes]);
        if if_none_match == Some(hash.as_str()) {
            if mobile_view {
                return Ok(json!({
                    "unchanged": true,
                    "state_hash": hash,
                    "state_cursor": self.revisions.state_revision(),
                }));
            }
            return Ok(json!({
                "unchanged": true,
                "changed": false,
                "revision": revision,
                "server_id": self.transport.identity,
                "github_revision": github_revision,
                "home": self.home,
                "state_hash": hash,
                "state_cursor": self.revisions.state_revision(),
            }));
        }
        snapshot.state_hash = Some(hash.clone());
        response["state_hash"] = json!(hash);
        let mut span = canban_profiler::Span::new("state.encode");
        span.counts(snapshot.cards.len(), 0);
        response["snapshot"] = serde_json::to_value(snapshot)?;
        response["config"] = serde_json::to_value(config)?;
        response["home"] = json!(self.home);
        response["hostname"] = json!(network::hostname_with(self.platform.exec_runner.as_ref()));
        Ok(response)
    }

    pub(super) fn runtime_state_response(&self, _p: &Value) -> Result<Value> {
        self.sim.record_runtime_state_call();
        let revision = self.state_cursor();
        Ok(json!({
            "server_id": self.transport.identity,
            "revision": revision,
            "runtime": self.runtime_state()?,
        }))
    }
}

fn sha256_hex_parts(parts: &[&[u8]]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Retain only small synchronization metadata, never a second JSON history tree.
pub(super) fn state_marker(state: &Value) -> Value {
    json!({"revision":state["revision"],"github_revision":state["github_revision"]})
}
