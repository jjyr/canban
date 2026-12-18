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

impl AppServer {
    pub(crate) fn fast_state_cursor(&self) -> Value {
        json!([
            self.identity,
            self.state_instance,
            self.db_changes.load(Ordering::SeqCst),
            self.state_revision.load(Ordering::SeqCst),
            self.observed_at.load(Ordering::SeqCst)
        ])
    }

    pub(crate) fn state_cursor(&self) -> Value {
        // total_changes catches writes from internal workers as well as public mutations.
        // Rolled-back/no-op writes may invalidate conservatively, never hide a change.
        let changes = self.store.lock().unwrap().db().conn.total_changes();
        self.db_changes.store(changes, Ordering::SeqCst);
        let observed_at = self.inventory.lock().unwrap().last_at;
        self.observed_at.store(observed_at, Ordering::SeqCst);
        json!([
            self.identity,
            self.state_instance,
            changes,
            self.state_revision.load(Ordering::SeqCst),
            observed_at
        ])
    }

    pub(super) fn state_response(&self, p: &Value) -> Result<Value> {
        self.app_state_calls.fetch_add(1, Ordering::SeqCst);
        let revision = self.state_cursor();
        let mobile_view = p["view"].as_str() == Some("mobile");
        let if_none_match = p["if_none_match"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let after_matches = !p["after"].is_null() && p["after"] == revision;
        let changed = !after_matches;
        let github_revision = self.github_revision.load(Ordering::SeqCst);

        let mut response = json!({
            "revision": revision,
            "changed": changed,
            "server_id": self.identity,
            "github_revision": github_revision,
        });
        if !changed {
            if if_none_match.is_some() {
                response["unchanged"] = json!(true);
                response["state_cursor"] = json!(self.state_revision.load(Ordering::SeqCst));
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
                    "state_cursor": self.state_revision.load(Ordering::SeqCst),
                }));
            }
            return Ok(json!({
                "unchanged": true,
                "changed": false,
                "revision": revision,
                "server_id": self.identity,
                "github_revision": github_revision,
                "home": self.home,
                "state_hash": hash,
                "state_cursor": self.state_revision.load(Ordering::SeqCst),
            }));
        }
        snapshot.state_hash = Some(hash.clone());
        response["state_hash"] = json!(hash);
        let mut span = canban_profiler::Span::new("state.encode");
        span.counts(snapshot.cards.len(), 0);
        response["snapshot"] = serde_json::to_value(snapshot)?;
        response["config"] = serde_json::to_value(config)?;
        response["home"] = json!(self.home);
        response["hostname"] = json!(network::hostname_with(self.exec_runner.as_ref()));
        Ok(response)
    }

    pub(super) fn runtime_state_response(&self, _p: &Value) -> Result<Value> {
        self.runtime_state_calls.fetch_add(1, Ordering::SeqCst);
        let revision = self.state_cursor();
        Ok(json!({
            "server_id": self.identity,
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
