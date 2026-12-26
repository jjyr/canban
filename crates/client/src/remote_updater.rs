//! Remote daemon update orchestration and bounded restart recovery.
//!
//! Encapsulates the `Updating` state transition RAII rollback guard (`UpdatingGuard`), the
//! `update.daemon` RPC invocation, bounded post-restart handshake polling (verifying version or
//! `server_id` rollover), and fallback reprobe cleanup.

use crate::{
    multi_host::MultiHostClient,
    session::{SessionConnectRequest, SingleHostSession},
};
use anyhow::{Context, Result, bail, ensure};
use canban_types::{AppEvent, HostConnectionState, HostTransport};
use serde_json::{Value, json};
use std::time::Duration;

const REMOTE_UPDATE_POLL_TIMEOUT_MS: u64 = 10_000;
const REMOTE_UPDATE_INITIAL_DELAY: Duration = Duration::from_millis(350);
const REMOTE_UPDATE_POLL_INTERVAL: Duration = Duration::from_millis(400);

/// RAII rollback guard ensuring a host's `updating` flag and connection state are restored if the
/// async update future is cancelled or exits early.
struct UpdatingGuard<'a> {
    client: &'a MultiHostClient,
    host_id: String,
    active: bool,
}

impl Drop for UpdatingGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        {
            let mut guard = self.client.hosts_lock().write().unwrap();
            if let Some(slot) = guard.get_mut(&self.host_id) {
                slot.updating = false;
                slot.wake.clear_retry();
                if slot.conn.is_updating() {
                    let next_state = if slot.saved.enabled {
                        HostConnectionState::Connecting
                    } else {
                        HostConnectionState::Offline {
                            error: "Disabled".into(),
                            cached_at: slot.cache.cached_at(),
                        }
                    };
                    slot.conn.set_state(next_state);
                }
            }
        }
        self.client.emit_host(
            &self.host_id,
            AppEvent::Changed {
                topic: "host",
                card_id: None,
            },
        );
        self.client.wake_host(&self.host_id);
    }
}

/// Orchestrates `update.daemon` on a remote host and tracks its restart back to `Connected`.
pub(crate) async fn update_remote_daemon_async(
    client: &MultiHostClient,
    host_id: &str,
) -> Result<Value> {
    ensure!(
        host_id != "local",
        "Use Settings -> Updates to update This Mac"
    );
    let (saved, prior_server_id) = {
        let mut guard = client.hosts_lock().write().unwrap();
        let slot = guard
            .get_mut(host_id)
            .with_context(|| format!("Unknown Canban host '{host_id}'"))?;
        if slot.updating || slot.conn.is_updating() {
            bail!(
                "Daemon update is already in progress on '{}'",
                slot.saved.name
            );
        }
        if matches!(slot.saved.transport, HostTransport::Local) {
            bail!("Cannot remote-update Local transport");
        }
        slot.updating = true;
        slot.clear_connection(HostConnectionState::Updating {
            version: String::new(),
        });
        (slot.saved.clone(), slot.saved.server_id.clone())
    };

    let mut guard = UpdatingGuard {
        client,
        host_id: host_id.to_owned(),
        active: true,
    };
    client.emit_host(
        host_id,
        AppEvent::Changed {
            topic: "host",
            card_id: None,
        },
    );
    client.wake_host(host_id);

    let params = json!({ "request_key": client.next_id() });
    let rpc_res = match client
        .connector_ref()
        .connect(
            &format!("{host_id}-update"),
            &saved.transport,
            client.device_name(),
            None,
        )
        .await
    {
        Ok(connected) => {
            let res = connected
                .transport
                .call_async("update.daemon", &params)
                .await;
            connected.transport.close();
            drop(connected.lease);
            res
        }
        Err(err) => Err(err),
    };

    let res = match rpc_res {
        Ok(val) => val,
        Err(err) => {
            guard.active = false;
            clear_updating_and_reprobe(client, host_id).await;
            client.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
            client.wake_host(host_id);
            return Err(err);
        }
    };

    if res["updated"] == true {
        let target_ver = res["version"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !target_ver.is_empty() {
            {
                let mut hguard = client.hosts_lock().write().unwrap();
                if let Some(slot) = hguard.get_mut(host_id)
                    && slot.updating
                {
                    slot.conn.set_state(HostConnectionState::Updating {
                        version: target_ver.clone(),
                    });
                }
            }
            client.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
        }

        let deadline_ms = client
            .now_ms()
            .saturating_add(REMOTE_UPDATE_POLL_TIMEOUT_MS);
        let mono_deadline =
            tokio::time::Instant::now() + Duration::from_millis(REMOTE_UPDATE_POLL_TIMEOUT_MS);
        tokio::time::sleep(REMOTE_UPDATE_INITIAL_DELAY).await;
        let mut connected = false;
        while tokio::time::Instant::now() < mono_deadline && client.now_ms() < deadline_ms {
            let (still_enabled, started_write_gen) = {
                let guard = client.hosts_lock().read().unwrap();
                guard
                    .get(host_id)
                    .map(|s| (s.saved.enabled, s.cache.remote_write_gen()))
                    .unwrap_or((false, 0))
            };
            if !still_enabled {
                break;
            }
            if let Ok(session) = SingleHostSession::connect_with_request(
                client.connector_ref(),
                SessionConnectRequest::new(host_id, &saved.transport, client.device_name())
                    .if_none_match(Some("*"))
                    .min_api_version(client.min_api_version()),
                client.clock_ref(),
            )
            .await
            {
                let version = session.handshake().ping["build"]["version"]
                    .as_str()
                    .or_else(|| session.handshake().ping["version"].as_str())
                    .unwrap_or("unknown");
                let new_sid = session.handshake().server_id.as_deref();
                let sid_changed = prior_server_id
                    .as_deref()
                    .zip(new_sid)
                    .is_some_and(|(old, cur)| old != cur);
                if target_ver.is_empty() || version == target_ver || sid_changed {
                    guard.active = false;
                    if client.adopt_restarted_session(host_id, session, started_write_gen) {
                        connected = true;
                    }
                    break;
                } else {
                    let (transport, lease, _) = session.into_parts();
                    transport.close();
                    drop(lease);
                }
            }
            tokio::time::sleep(REMOTE_UPDATE_POLL_INTERVAL).await;
        }

        if !connected {
            guard.active = false;
            clear_updating_and_reprobe(client, host_id).await;
        }

        client.emit_host(
            host_id,
            AppEvent::Changed {
                topic: if connected { "resync" } else { "host" },
                card_id: None,
            },
        );
        client.wake_host(host_id);
    } else {
        guard.active = false;
        clear_updating_and_reprobe(client, host_id).await;
        client.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "host",
                card_id: None,
            },
        );
        client.wake_host(host_id);
    }
    Ok(res)
}

async fn clear_updating_and_reprobe(client: &MultiHostClient, host_id: &str) {
    {
        let mut guard = client.hosts_lock().write().unwrap();
        if let Some(slot) = guard.get_mut(host_id) {
            slot.updating = false;
            slot.wake.clear_retry();
            let next_state = if slot.saved.enabled {
                HostConnectionState::Connecting
            } else {
                HostConnectionState::Offline {
                    error: "Disabled".into(),
                    cached_at: slot.cache.cached_at(),
                }
            };
            slot.clear_connection(next_state);
        }
    }
    let _ = client.sync_one_host_once(host_id).await;
}
