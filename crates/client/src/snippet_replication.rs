//! Bidirectional Global Prompt Snippets replication across paired hosts.
//!
//! Uses `snippet.global.sync` on both the local [`LocalHostDriver`] and each connected remote
//! [`ClientTransport`]:
//! - Zero remote RPCs / zero bytes when `remote.global_snippets_fingerprint == local_fp`.
//! - Single-RTT bidirectional CRDT merge (`LWW + tombstone + monotone usage counters`) when
//!   fingerprints diverge.
//! - Per-host single-flight + dirty coalescing prevents sync storms, ping-pong loops, and
//!   lock-across-await deadlocks, while transitive fan-out propagates remote edits across hubs.

use crate::MultiHostClient;
use canban_types::AppEvent;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

/// Defensive upper bound on consecutive coalesced sync passes for a single host task.
const MAX_COALESCED_PASSES: usize = 8;

#[derive(Default)]
struct HostSyncState {
    in_flight: bool,
    dirty: bool,
    /// `(converged_fp, remote_snap_fp_at_sync)` recorded when a sync pass completes so a
    /// duplicate trigger arriving before the remote's follow-up push snapshot does not re-send.
    last_converged: Option<(String, Option<String>)>,
}

/// Coordinates fingerprint-gated, single-flight bidirectional Global Prompt Snippet replication
/// between the local host and all connected enabled remote hosts.
#[derive(Default)]
pub(crate) struct GlobalSnippetReplicator {
    states: Mutex<BTreeMap<String, HostSyncState>>,
}

struct InFlightResetGuard<'a> {
    replicator: &'a GlobalSnippetReplicator,
    host_id: &'a str,
    disarmed: bool,
}

impl Drop for InFlightResetGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed
            && let Ok(mut guard) = self.replicator.states.lock()
            && let Some(st) = guard.get_mut(self.host_id)
        {
            st.in_flight = false;
        }
    }
}

impl GlobalSnippetReplicator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Clears cached convergence state for `host_id` (e.g. on connect/reconnect or host disable).
    pub(crate) fn reset_host(&self, host_id: &str) {
        if let Ok(mut guard) = self.states.lock()
            && let Some(st) = guard.get_mut(host_id)
        {
            st.last_converged = None;
        }
    }

    /// Removes all tracked sync state for a removed host.
    pub(crate) fn remove_host(&self, host_id: &str) {
        if let Ok(mut guard) = self.states.lock() {
            guard.remove(host_id);
        }
    }

    /// Schedules a single-flight sync task for `host_id` if one is not already running.
    /// Returns `true` when the caller should spawn a runner task, or `false` if coalesced into an
    /// already in-flight task.
    fn try_acquire(&self, host_id: &str) -> bool {
        let mut guard = self.states.lock().unwrap();
        let st = guard.entry(host_id.to_owned()).or_default();
        if st.in_flight {
            st.dirty = true;
            return false;
        }
        st.in_flight = true;
        st.dirty = false;
        true
    }

    fn take_dirty_or_release(&self, host_id: &str) -> bool {
        let mut guard = self.states.lock().unwrap();
        if let Some(st) = guard.get_mut(host_id) {
            if st.dirty {
                st.dirty = false;
                return true;
            }
            st.in_flight = false;
        }
        false
    }

    fn matches_last_converged(
        &self,
        host_id: &str,
        local_fp: &str,
        remote_snap_fp: Option<&str>,
    ) -> bool {
        let guard = self.states.lock().unwrap();
        guard.get(host_id).is_some_and(|st| {
            st.last_converged
                .as_ref()
                .is_some_and(|(fp, rfp)| fp == local_fp && rfp.as_deref() == remote_snap_fp)
        })
    }

    fn record_converged(
        &self,
        host_id: &str,
        converged_fp: String,
        remote_snap_fp: Option<String>,
    ) {
        let mut guard = self.states.lock().unwrap();
        let st = guard.entry(host_id.to_owned()).or_default();
        st.last_converged = Some((converged_fp, remote_snap_fp));
    }

    fn remote_matches_converged(&self, host_id: &str, remote_snap_fp: Option<&str>) -> bool {
        let Some(rfp) = remote_snap_fp else {
            return false;
        };
        let guard = self.states.lock().unwrap();
        guard.get(host_id).is_some_and(|st| {
            !st.in_flight
                && st
                    .last_converged
                    .as_ref()
                    .is_some_and(|(converged_fp, _)| converged_fp == rfp)
        })
    }

    /// Schedules bidirectional Global Snippet sync for either a single `target_host_id` or all
    /// connected enabled remote hosts (optionally excluding `exclude_host_id` during transitive
    /// fan-out).
    pub(crate) fn trigger(
        &self,
        client: &Arc<MultiHostClient>,
        target_host_id: Option<&str>,
        exclude_host_id: Option<&str>,
        reset_host_state: bool,
    ) {
        if client.local_host.is_none() {
            return;
        }
        let targets: Vec<(String, Option<String>)> = {
            let guard = client.hosts.read().unwrap();
            guard
                .iter()
                .filter(|(id, slot)| {
                    slot.saved.enabled
                        && slot.conn.has_client()
                        && target_host_id.is_none_or(|t| t == id.as_str())
                        && exclude_host_id.is_none_or(|ex| ex != id.as_str())
                })
                .map(|(id, slot)| {
                    (
                        id.clone(),
                        slot.cache.snapshot().global_snippets_fingerprint.clone(),
                    )
                })
                .collect()
        };
        for (hid, remote_snap_fp) in targets {
            if reset_host_state {
                self.reset_host(&hid);
            } else if target_host_id.is_some()
                && self.remote_matches_converged(&hid, remote_snap_fp.as_deref())
            {
                // Remote snapshot push did not change its global snippet fingerprint; skip even
                // the local probe RPC.
                continue;
            }
            if !self.try_acquire(&hid) {
                continue;
            }
            let c = Arc::clone(client);
            client.runtime_handle.spawn(async move {
                c.snippet_replicator.run_host_loop(&c, &hid).await;
            });
        }
    }

    async fn run_host_loop(&self, client: &Arc<MultiHostClient>, host_id: &str) {
        let mut guard = InFlightResetGuard {
            replicator: self,
            host_id,
            disarmed: false,
        };
        for _ in 0..MAX_COALESCED_PASSES {
            let needs_followup = self.sync_host_once(client, host_id).await.unwrap_or(false);
            if needs_followup {
                continue;
            }
            if !self.take_dirty_or_release(host_id) {
                guard.disarmed = true;
                return;
            }
        }
        // Defensive cap reached: release in_flight so future events can schedule again.
        if let Ok(mut states) = self.states.lock()
            && let Some(st) = states.get_mut(host_id)
        {
            st.in_flight = false;
            st.dirty = false;
        }
        guard.disarmed = true;
    }

    /// Executes one bidirectional sync pass with `host_id`.
    /// Returns `Ok(true)` when a concurrent local edit raced the in-flight remote RPC and an
    /// immediate follow-up pass is required to push the newly merged local state to remote.
    async fn sync_host_once(
        &self,
        client: &Arc<MultiHostClient>,
        host_id: &str,
    ) -> anyhow::Result<bool> {
        let Some(local) = &client.local_host else {
            return Ok(false);
        };
        let (remote_transport, remote_snap_fp) = {
            let guard = client.hosts.read().unwrap();
            let Some(slot) = guard.get(host_id) else {
                return Ok(false);
            };
            if !slot.saved.enabled {
                return Ok(false);
            }
            let Some(transport) = slot.conn.client_cloned() else {
                return Ok(false);
            };
            let fp = slot.cache.snapshot().global_snippets_fingerprint.clone();
            (transport, fp)
        };

        // Use async local transport (Unix socket on Desktop, framed Noise TCP in DST) so we never
        // block Tokio workers or violate framed-local DST transport invariants.
        let local_transport = local.connect_push_transport().await?;

        // Fast local check: probe local with `remote_snap_fp` so if they already match we avoid
        // both serializing local records AND making any remote RPC (0 remote bytes).
        let local_probe_params = match remote_snap_fp.as_deref() {
            Some(rfp) => json!({ "fingerprint": rfp }),
            None => json!({}),
        };
        let local_probe = local_transport
            .call_async("snippet.global.sync", &local_probe_params)
            .await?;
        if local_probe["matched"].as_bool() == Some(true) {
            if let Some(fp) = local_probe["fingerprint"].as_str() {
                self.record_converged(host_id, fp.to_owned(), remote_snap_fp);
            }
            return Ok(false);
        }

        let Some(local_fp) = local_probe["fingerprint"].as_str().map(str::to_owned) else {
            return Ok(false);
        };
        if self.matches_last_converged(host_id, &local_fp, remote_snap_fp.as_deref()) {
            return Ok(false);
        }
        let local_records = local_probe["records"].clone();

        // Single-RTT bidirectional merge on remote host.
        let remote_res = remote_transport
            .call_async(
                "snippet.global.sync",
                &json!({
                    "fingerprint": local_fp,
                    "records": local_records,
                }),
            )
            .await?;

        if remote_res["matched"].as_bool() == Some(true) {
            self.record_converged(host_id, local_fp, remote_snap_fp);
            return Ok(false);
        }

        let merged_fp = remote_res["fingerprint"].as_str().map(str::to_owned);
        let merged_records = remote_res["records"].clone();
        let remote_applied = remote_res["applied"].as_u64().unwrap_or(0);

        let mut local_applied = 0u64;
        let mut final_fp = merged_fp.clone().unwrap_or_else(|| local_fp.clone());

        if merged_fp.as_deref() != Some(local_fp.as_str()) && merged_records.is_array() {
            let local_merge_res = local_transport
                .call_async(
                    "snippet.global.sync",
                    &json!({
                        "fingerprint": merged_fp,
                        "records": merged_records,
                    }),
                )
                .await?;
            local_applied = local_merge_res["applied"].as_u64().unwrap_or(0);
            if let Some(fp) = local_merge_res["fingerprint"].as_str() {
                final_fp = fp.to_owned();
            }
        }

        let concurrent_local_edit = merged_fp.as_deref() != Some(final_fp.as_str());
        if concurrent_local_edit {
            // Local mutated while the remote RPC was in flight; do NOT mark converged — clear
            // cache and run an immediate follow-up pass to push the concurrent edit to remote.
            self.reset_host(host_id);
        } else {
            self.record_converged(host_id, final_fp, remote_snap_fp);
        }

        if local_applied > 0 {
            client.emit_host(
                "local",
                AppEvent::Changed {
                    topic: "application",
                    card_id: None,
                },
            );
            // Transitive hub propagation: fan out newly merged global snippets to all other
            // connected remote hosts (excluding `host_id` which already has them).
            self.trigger(client, None, Some(host_id), false);
        }

        if remote_applied > 0 {
            let has_active_push = {
                let guard = client.hosts.read().unwrap();
                guard
                    .get(host_id)
                    .is_some_and(|slot| slot.conn.push_stream_active())
            };
            if !has_active_push {
                client.wake_host(host_id);
            }
        }

        Ok(concurrent_local_edit)
    }
}
