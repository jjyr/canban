//! Pointer-only Global Environment & Secrets replication across remote hosts.
//!
//! Privately owns the optional [`GlobalEnvSyncProvider`] so secrets are never written into
//! persisted `.outbox.json` files: outbox entries store empty pointer mutations whose live
//! payload and content fingerprint are materialized only at replay time.

use crate::{
    capabilities::GlobalEnvSyncProvider, slot::RemoteHostSlot,
    store::save_global_env_sync_fingerprint_with_durability,
};
use anyhow::Result;
use canban_context::FsDurability;
use canban_sync::{
    Outbox,
    outbox::{Mutation, MutationKind, MutationState, UpdateBase},
};
use canban_types::{GlobalEnvSyncHostFailure, GlobalEnvSyncStatus, GlobalEnvSyncSummary, IdGen};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, RwLock},
};

/// Owns the local Global Environment sync provider and encapsulates pointer-only outbox
/// scheduling, live payload resolution, fingerprint persistence, and per-host status reporting.
pub(crate) struct GlobalEnvReplicator {
    provider: Option<Arc<dyn GlobalEnvSyncProvider>>,
}

impl GlobalEnvReplicator {
    pub(crate) fn new(provider: Option<Arc<dyn GlobalEnvSyncProvider>>) -> Self {
        Self { provider }
    }

    /// Enqueues pointer-only `SyncGlobalEnv` mutations into matching enabled remote hosts'
    /// outboxes. Returns `(enqueued_any, connected_host_ids_to_drain)`.
    pub(crate) fn enqueue_for(
        &self,
        hosts: &RwLock<BTreeMap<String, RemoteHostSlot>>,
        host_ids: Option<&[String]>,
        id_gen: &dyn IdGen,
        now_ms: u64,
    ) -> (bool, Vec<String>) {
        let targets: Vec<(String, Arc<Mutex<Outbox>>, bool)> = {
            let guard = hosts.read().unwrap();
            guard
                .iter()
                .filter(|(id, slot)| {
                    slot.saved.enabled && host_ids.is_none_or(|list| list.iter().any(|x| x == *id))
                })
                .map(|(id, slot)| (id.clone(), slot.sync.outbox_arc(), slot.conn.has_client()))
                .collect()
        };
        if targets.is_empty() {
            return (false, Vec::new());
        }
        let mut connected_targets = Vec::new();
        for (hid, outbox_arc, connected) in targets {
            let mutation = Mutation {
                id: id_gen.next_uuid().to_string(),
                host_id: hid.clone(),
                card_id: String::new(),
                kind: MutationKind::SyncGlobalEnv,
                params: json!({}),
                base: UpdateBase::default(),
                sent_params: Value::Null,
                retry_same_params: false,
                state: MutationState::Queued,
                created_at: now_ms,
                attempts: 0,
            };
            if let Ok(mut ob) = outbox_arc.lock() {
                let _ = ob.enqueue(mutation);
                let _ = ob.save();
            }
            if connected {
                connected_targets.push(hid);
            }
        }
        (true, connected_targets)
    }

    /// Resolves the live `env.global.sync` wire payload and fingerprint at replay time.
    pub(crate) fn build_wire_payload(
        &self,
        fallback_params: Value,
    ) -> (Result<Value>, Option<String>) {
        if let Some(provider) = &self.provider {
            match provider.build_sync_payload() {
                Ok((wire_params, fp)) => (Ok(wire_params), fp),
                Err(e) => (Err(e), None),
            }
        } else {
            (Ok(fallback_params), None)
        }
    }

    /// Persists the synced global-env fingerprint for `host_id` after a successful replay.
    pub(crate) fn persist_synced_fingerprint(
        &self,
        data_dir: &Path,
        host_id: &str,
        fingerprint: Option<&str>,
        fs_durability: FsDurability,
    ) {
        save_global_env_sync_fingerprint_with_durability(
            data_dir,
            host_id,
            fingerprint,
            fs_durability,
        );
    }

    /// Computes detailed per-host global-env replication status across all enabled remote hosts.
    pub(crate) fn status(
        &self,
        hosts: &RwLock<BTreeMap<String, RemoteHostSlot>>,
    ) -> GlobalEnvSyncStatus {
        let local_fp = self.provider.as_ref().and_then(|p| p.current_fingerprint());
        let guard = hosts.read().unwrap();
        let mut status = GlobalEnvSyncStatus::default();
        for slot in guard.values() {
            if !slot.saved.enabled {
                continue;
            }
            status.total_remote_hosts += 1;
            let mut failed_message: Option<String> = None;
            let mut has_in_flight = false;
            let mut has_queued = false;
            {
                let ob = slot.sync.lock_outbox();
                for m in &ob.ops {
                    if m.kind != MutationKind::SyncGlobalEnv {
                        continue;
                    }
                    match &m.state {
                        MutationState::Failed { message } => {
                            if failed_message.is_none() {
                                failed_message = Some(message.clone());
                            }
                        }
                        MutationState::Conflict { .. } => {
                            if failed_message.is_none() {
                                failed_message = Some("Sync conflict".into());
                            }
                        }
                        MutationState::InFlight => has_in_flight = true,
                        MutationState::Queued => has_queued = true,
                    }
                }
            }
            let host_name = slot.saved.name.clone();
            if let Some(message) = failed_message {
                status.failed_hosts.push(GlobalEnvSyncHostFailure {
                    host_id: slot.saved.id.clone(),
                    host_name,
                    message,
                });
            } else if has_in_flight
                || (has_queued && (slot.conn.has_client() || slot.sync.is_draining()))
            {
                status.syncing_hosts.push(host_name);
            } else if has_queued {
                status.queued_hosts.push(host_name);
            } else if local_fp
                .as_deref()
                .is_some_and(|fp| slot.cache.global_env_synced_fingerprint() != Some(fp))
            {
                status.unsynced_hosts.push(host_name);
            } else {
                status.synced_hosts.push(host_name);
            }
        }
        status
    }

    /// Summarizes synced vs pending remote hosts for compact UI indicators.
    pub(crate) fn summary(
        &self,
        hosts: &RwLock<BTreeMap<String, RemoteHostSlot>>,
    ) -> GlobalEnvSyncSummary {
        if self.provider.is_some() {
            let status = self.status(hosts);
            let mut pending_hosts = Vec::with_capacity(
                status.syncing_hosts.len()
                    + status.queued_hosts.len()
                    + status.unsynced_hosts.len()
                    + status.failed_hosts.len(),
            );
            for name in status
                .syncing_hosts
                .iter()
                .chain(status.queued_hosts.iter())
                .chain(status.unsynced_hosts.iter())
                .chain(status.failed_hosts.iter().map(|f| &f.host_name))
            {
                if !pending_hosts.contains(name) {
                    pending_hosts.push(name.clone());
                }
            }
            return GlobalEnvSyncSummary {
                synced_hosts: status.synced_hosts.len(),
                pending_hosts,
                total_remote_hosts: status.total_remote_hosts,
            };
        }
        let guard = hosts.read().unwrap();
        let enabled: Vec<&RemoteHostSlot> = guard.values().filter(|s| s.saved.enabled).collect();
        let total_remote_hosts = enabled.len();
        let mut pending_hosts = Vec::new();
        let mut synced_hosts = 0;
        for slot in enabled {
            let outbox = slot.sync.lock_outbox();
            let has_pending_env = outbox
                .ops
                .iter()
                .any(|m| m.kind == MutationKind::SyncGlobalEnv);
            if has_pending_env || !slot.conn.has_client() {
                pending_hosts.push(slot.saved.name.clone());
            } else {
                synced_hosts += 1;
            }
        }
        GlobalEnvSyncSummary {
            synced_hosts,
            pending_hosts,
            total_remote_hosts,
        }
    }
}
