//! Push-stream supervision, debounce/retry scheduling, legacy poll fallback, and deterministic
//! reconnect backoff for local and remote Canban hosts.
//!
//! Encapsulates all push timing parameters, topic precedence rules, decoupled push-reader task
//! lifecycle (`PushReaderGuard`), and the `PendingRefresh` debounce/retry state machine so
//! [`MultiHostClient`] does not manage push-stream scheduling internals directly.

use crate::{
    capabilities::LocalHostDriver,
    multi_host::{
        ClientEvent, MultiHostClient, is_auth_error, is_connection_error,
        is_transient_storage_error,
    },
    push::{
        AsyncSubscribeStream, HeartbeatTimeout, PushFrame, SubscribeHandshake, open_async_subscribe,
    },
    session::ApiMismatchError,
    slot::{WakeFlags, is_runtime_topic},
};
use anyhow::Result;
use canban_transport::{ClientTransport, HostKeyMismatchError};
use canban_types::AppEvent;
use serde_json::Value;
use std::{
    ops::ControlFlow,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{Notify, mpsc, watch};

const PUSH_DEBOUNCE: Duration = Duration::from_millis(30);
const PUSH_MAX_DEBOUNCE: Duration = Duration::from_millis(100);
const PUSH_REFRESH_RETRY_BASE_MS: u64 = 200;
const PUSH_REFRESH_RETRY_MAX_MS: u64 = 2_000;
const PUSH_REFRESH_MAX_NON_STORAGE_RETRIES: u32 = 8;
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(10);
pub(crate) const API_MISMATCH_RETRY_DELAY: Duration = Duration::from_secs(30);
const LEGACY_POLL_INTERVAL: Duration = Duration::from_secs(5);
const SUBSCRIBE_TOPICS: &[&str] = &["snapshot", "update", "utilities", "usage", "herdr"];

fn is_unsupported_subscribe_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("Unknown operation") && msg.contains("app.subscribe")
}

fn merge_push_topic(current: &'static str, incoming: &'static str) -> &'static str {
    if current == "resync" || incoming == "resync" {
        "resync"
    } else if current == "github" || incoming == "github" {
        "github"
    } else if !is_runtime_topic(current) && is_runtime_topic(incoming) {
        current
    } else {
        incoming
    }
}

/// Deterministic bounded reconnect backoff jitter in `[0%, +25%]` of `base`, capped at
/// `MAX_BACKOFF`, derived purely from `(host_id, attempt)` so multi-host reconnects do not
/// synchronize into thundering-herd storms while remaining 100% deterministic in DST.
fn jittered_reconnect_backoff(base: Duration, host_id: &str, attempt: u32) -> Duration {
    let base_ms = base.as_millis() as u64;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in host_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= u64::from(attempt).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    let spread = (base_ms / 4).max(1);
    let jitter_ms = h % (spread + 1);
    Duration::from_millis(base_ms.saturating_add(jitter_ms)).min(MAX_BACKOFF)
}

/// Pure bounded exponential backoff (200ms..=2000ms) for push-supervisor refresh retries
/// after transient non-connection, non-auth errors.
fn push_refresh_retry_delay_ms(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(4);
    PUSH_REFRESH_RETRY_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(PUSH_REFRESH_RETRY_MAX_MS)
}

#[derive(Clone, Debug)]
struct PendingRefresh {
    topic: &'static str,
    card_id: Option<String>,
    latest_marker: Value,
    deadline: tokio::time::Instant,
    max_deadline: tokio::time::Instant,
    retry_attempts: u32,
}

impl PendingRefresh {
    fn schedule_push(
        pending: &mut Option<Self>,
        topic: &'static str,
        card_id: Option<String>,
        marker: Value,
        now: tokio::time::Instant,
    ) {
        let rev_present = !marker["revision"].is_null();
        match pending {
            Some(p) => {
                p.topic = merge_push_topic(p.topic, topic);
                if p.card_id != card_id {
                    p.card_id = None;
                }
                if rev_present {
                    p.latest_marker = marker;
                }
                if p.retry_attempts == 0 {
                    p.deadline = (now + PUSH_DEBOUNCE).min(p.max_deadline);
                }
            }
            None => {
                *pending = Some(Self {
                    topic,
                    card_id,
                    latest_marker: marker,
                    deadline: now + PUSH_DEBOUNCE,
                    max_deadline: now + PUSH_MAX_DEBOUNCE,
                    retry_attempts: 0,
                });
            }
        }
    }

    fn seed_retry(
        topic: &'static str,
        card_id: Option<String>,
        latest_marker: Value,
        err: &anyhow::Error,
        now: tokio::time::Instant,
    ) -> Option<Self> {
        Self {
            topic,
            card_id,
            latest_marker,
            deadline: now,
            max_deadline: now,
            retry_attempts: 0,
        }
        .requeue_after_error(err, now)
    }

    fn requeue_after_error(
        mut self,
        err: &anyhow::Error,
        now: tokio::time::Instant,
    ) -> Option<Self> {
        let next_attempt = self.retry_attempts.saturating_add(1);
        if !is_transient_storage_error(err) && next_attempt > PUSH_REFRESH_MAX_NON_STORAGE_RETRIES {
            return None;
        }
        let delay = Duration::from_millis(push_refresh_retry_delay_ms(next_attempt));
        self.retry_attempts = next_attempt;
        self.deadline = now + delay;
        self.max_deadline = self.deadline;
        Some(self)
    }
}

enum PushControlMsg {
    StateChanged {
        topic: &'static str,
        card_id: Option<String>,
        marker: Value,
    },
    FlushReadCache,
    Closed {
        reason: String,
        is_auth: bool,
        heartbeat_timeout: bool,
    },
}

struct PushReaderGuard {
    weak_client: Weak<MultiHostClient>,
    host_id: String,
    conn_gen: u64,
    handle: tokio::task::JoinHandle<()>,
}

impl PushReaderGuard {
    fn spawn(
        weak_client: Weak<MultiHostClient>,
        host_id: String,
        conn_gen: u64,
        mut stream: AsyncSubscribeStream,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> (mpsc::UnboundedReceiver<PushControlMsg>, Self) {
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel::<PushControlMsg>();
        let reader_weak = Weak::clone(&weak_client);
        let reader_host_id = host_id.clone();
        let handle = tokio::spawn(async move {
            let record_heartbeat = |rc: &MultiHostClient, sync_cache: bool| {
                let now_ms = rc.now_ms();
                let mut guard = rc.hosts_lock().write().unwrap();
                if let Some(slot) = guard.get_mut(&reader_host_id)
                    && slot.conn.record_heartbeat(conn_gen, now_ms)
                    && sync_cache
                {
                    slot.cache.record_heartbeat_sync(now_ms);
                }
            };
            loop {
                let frame_res = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => break,
                    res = stream.next_frame() => res,
                };
                let Some(rc) = reader_weak.upgrade() else {
                    break;
                };
                match frame_res {
                    Ok(Some(PushFrame::Heartbeat)) => record_heartbeat(&rc, true),
                    Ok(Some(PushFrame::StateChanged {
                        topic,
                        card_id,
                        marker,
                    })) => {
                        record_heartbeat(&rc, false);
                        if matches!(topic, "bot_commands" | "acp_runtimes") {
                            rc.emit_host(&reader_host_id, AppEvent::Changed { topic, card_id });
                        } else if ctrl_tx
                            .send(PushControlMsg::StateChanged {
                                topic,
                                card_id,
                                marker,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(PushFrame::UpdateChanged(state))) => {
                        rc.emit(ClientEvent::UpdateChanged {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::UtilitiesChanged(state))) => {
                        rc.emit(ClientEvent::UtilitiesChanged {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::UsageChanged(state))) => {
                        rc.emit(ClientEvent::UsageChanged {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::HerdrInstall(state))) => {
                        rc.emit(ClientEvent::HerdrInstall {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::ChatDelta {
                        seq,
                        thread_id,
                        patch,
                        message,
                    })) => {
                        let patch_for_cache = patch.clone();
                        let message_for_cache = message.clone();
                        let tid_for_cache = thread_id.clone();
                        // Emit `ClientEvent::ChatDelta` to UI subscribers IMMEDIATELY BEFORE
                        // touching `ReadCache` (which runs in-memory only with zero disk I/O).
                        rc.emit(ClientEvent::ChatDelta {
                            host_id: reader_host_id.clone(),
                            seq,
                            thread_id,
                            patch,
                            message,
                        });
                        record_heartbeat(&rc, false);
                        if rc.apply_chat_delta_in_memory_to_read_cache(
                            &reader_host_id,
                            &tid_for_cache,
                            patch_for_cache.as_ref(),
                            message_for_cache.as_ref(),
                        ) {
                            let _ = ctrl_tx.send(PushControlMsg::FlushReadCache);
                        }
                    }
                    Ok(Some(PushFrame::OrchestrationDelta {
                        seq,
                        thread_id,
                        swarm_id,
                        run_id,
                        board_head_seq,
                    })) => {
                        rc.emit(ClientEvent::OrchestrationDelta {
                            host_id: reader_host_id.clone(),
                            seq,
                            thread_id,
                            swarm_id,
                            run_id,
                            board_head_seq,
                        });
                    }
                    Ok(None) => {
                        let _ = ctrl_tx.send(PushControlMsg::Closed {
                            reason: "Server closed push subscription".into(),
                            is_auth: false,
                            heartbeat_timeout: false,
                        });
                        break;
                    }
                    Err(err) => {
                        let heartbeat_timeout = err
                            .downcast_ref::<std::io::Error>()
                            .and_then(std::io::Error::get_ref)
                            .is_some_and(|cause| cause.is::<HeartbeatTimeout>());
                        let _ = ctrl_tx.send(PushControlMsg::Closed {
                            reason: err.to_string(),
                            is_auth: is_auth_error(&err),
                            heartbeat_timeout,
                        });
                        break;
                    }
                }
            }
        });
        (
            ctrl_rx,
            Self {
                weak_client,
                host_id,
                conn_gen,
                handle,
            },
        )
    }
}

impl Drop for PushReaderGuard {
    fn drop(&mut self) {
        self.handle.abort();
        if let Some(rc) = self.weak_client.upgrade() {
            rc.deactivate_push_stream(&self.host_id, self.conn_gen);
        }
    }
}

/// Supervises the built-in `"local"` daemon's push subscription stream.
pub(crate) async fn local_push_supervisor(
    weak_client: Weak<MultiHostClient>,
    local_host: Arc<dyn LocalHostDriver>,
    wake_notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut last = Value::Null;
    let mut woken_by_foreground = false;
    loop {
        if *shutdown_rx.borrow() || weak_client.strong_count() == 0 {
            return;
        }
        let transport_res = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            res = local_host.connect_push_transport() => res,
        };
        let transport = match transport_res {
            Ok(t) => t,
            Err(_) => {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => return,
                    _ = wake_notify.notified() => {
                        woken_by_foreground = true;
                        continue;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
                }
            }
        };
        let open_res = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            res = open_async_subscribe(&transport, &last["revision"], SUBSCRIBE_TOPICS, None) => res,
        };
        let (mut stream, handshake) = match open_res {
            Ok(v) => v,
            Err(_) => {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => return,
                    _ = wake_notify.notified() => {
                        woken_by_foreground = true;
                        continue;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
                }
            }
        };
        let force_resync = std::mem::take(&mut woken_by_foreground);
        if !handshake.marker["revision"].is_null() {
            last = handshake.marker;
        }
        if handshake.changed || force_resync {
            if let Some(rc) = weak_client.upgrade() {
                rc.emit_host(
                    "local",
                    AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                );
                rc.trigger_global_snippet_sync(None, false);
            } else {
                return;
            }
        }

        loop {
            let next = tokio::select! {
                biased;
                _ = shutdown_rx.changed() => return,
                _ = wake_notify.notified() => {
                    woken_by_foreground = true;
                    break;
                }
                res = stream.next_frame() => res,
            };
            let Some(rc) = weak_client.upgrade() else {
                return;
            };
            match next {
                Ok(Some(PushFrame::Heartbeat)) => {}
                Ok(Some(PushFrame::StateChanged {
                    topic,
                    card_id,
                    marker,
                })) => {
                    if !marker["revision"].is_null() {
                        last = marker;
                    }
                    rc.emit_host("local", AppEvent::Changed { topic, card_id });
                    if matches!(topic, "application" | "resync") {
                        rc.trigger_global_snippet_sync(None, false);
                    }
                }
                Ok(Some(PushFrame::UpdateChanged(state))) => {
                    rc.emit(ClientEvent::UpdateChanged {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::UtilitiesChanged(state))) => {
                    rc.emit(ClientEvent::UtilitiesChanged {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::UsageChanged(state))) => {
                    rc.emit(ClientEvent::UsageChanged {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::HerdrInstall(state))) => {
                    rc.emit(ClientEvent::HerdrInstall {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::ChatDelta {
                    seq,
                    thread_id,
                    patch,
                    message,
                })) => {
                    rc.emit(ClientEvent::ChatDelta {
                        host_id: "local".into(),
                        seq,
                        thread_id,
                        patch,
                        message,
                    });
                }
                Ok(Some(PushFrame::OrchestrationDelta {
                    seq,
                    thread_id,
                    swarm_id,
                    run_id,
                    board_head_seq,
                })) => {
                    rc.emit(ClientEvent::OrchestrationDelta {
                        host_id: "local".into(),
                        seq,
                        thread_id,
                        swarm_id,
                        run_id,
                        board_head_seq,
                    });
                }
                Ok(None) | Err(_) => break,
            }
        }
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
}

struct ConnectedTransport {
    transport: Arc<ClientTransport>,
    conn_gen: u64,
    last_marker: Value,
}

enum SlotAction {
    Exit,
    WaitPaused,
    WaitRetry(Duration),
    Dial,
    Connected(ConnectedTransport),
}

enum TransportStep {
    Ready(ConnectedTransport),
    Retry,
    Exit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Shutdown,
    Woken,
    Elapsed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionExit {
    Disconnected,
    Shutdown,
}

struct HostSupervisor {
    weak_client: Weak<MultiHostClient>,
    host_id: String,
    epoch: u64,
    notify: Arc<Notify>,
    shutdown_rx: watch::Receiver<bool>,
    backoff: Duration,
    reconnect_attempt: u32,
}

impl HostSupervisor {
    fn is_active_session(&self, conn_gen: u64) -> bool {
        self.weak_client
            .upgrade()
            .is_some_and(|rc| rc.is_active_host_session(&self.host_id, self.epoch, conn_gen))
    }

    fn is_slot_current(&self) -> bool {
        self.weak_client.upgrade().is_some_and(|rc| {
            rc.hosts_lock()
                .read()
                .unwrap()
                .get(&self.host_id)
                .is_some_and(|s| s.saved.enabled && s.conn.supervisor_epoch() == self.epoch)
        })
    }

    fn reset_backoff(&mut self) {
        self.backoff = INITIAL_BACKOFF;
        self.reconnect_attempt = 0;
    }

    fn disconnect_slot(&self, rc: &MultiHostClient, conn_gen: u64, reason: String, is_auth: bool) {
        rc.mark_slot_disconnected(&self.host_id, Some(conn_gen), reason, is_auth, false);
    }

    fn disconnect_if_fatal(
        &self,
        rc: &MultiHostClient,
        conn_gen: u64,
        err: &anyhow::Error,
    ) -> bool {
        let is_auth = is_auth_error(err);
        if is_auth || is_connection_error(err) {
            self.disconnect_slot(rc, conn_gen, err.to_string(), is_auth);
            true
        } else {
            false
        }
    }

    async fn wait_for_wake(&mut self) -> WaitOutcome {
        tokio::select! {
            biased;
            _ = self.shutdown_rx.changed() => WaitOutcome::Shutdown,
            _ = self.notify.notified() => WaitOutcome::Woken,
        }
    }

    async fn wait_scheduled_retry(&mut self, delay: Duration) -> WaitOutcome {
        canban_types::dst_mark!("push_supervisor.retry_scheduled");
        if let Some(rc) = self.weak_client.upgrade() {
            rc.schedule_host_retry(&self.host_id, self.epoch, delay);
        }
        tokio::select! {
            biased;
            _ = self.shutdown_rx.changed() => WaitOutcome::Shutdown,
            _ = self.notify.notified() => {
                self.reset_backoff();
                WaitOutcome::Woken
            }
            _ = tokio::time::sleep(delay) => WaitOutcome::Elapsed,
        }
    }

    async fn wait_backoff_or_notify(&mut self) -> ControlFlow<()> {
        let wait = jittered_reconnect_backoff(self.backoff, &self.host_id, self.reconnect_attempt);
        match self.wait_scheduled_retry(wait).await {
            WaitOutcome::Shutdown => ControlFlow::Break(()),
            WaitOutcome::Woken => ControlFlow::Continue(()),
            WaitOutcome::Elapsed => {
                self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
                self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                ControlFlow::Continue(())
            }
        }
    }

    fn inspect_slot(&self, rc: &MultiHostClient) -> SlotAction {
        let now_ms = rc.now_ms();
        let guard = rc.hosts_lock().read().unwrap();
        let Some(slot) = guard.get(&self.host_id) else {
            return SlotAction::Exit;
        };
        if !slot.saved.enabled || slot.conn.supervisor_epoch() != self.epoch {
            return SlotAction::Exit;
        }
        if slot.updating || slot.conn.is_halted() {
            return SlotAction::WaitPaused;
        }
        if let Some((transport, conn_gen)) = slot.conn.client_with_gen() {
            return SlotAction::Connected(ConnectedTransport {
                transport,
                conn_gen,
                last_marker: slot.cache.last_marker().clone(),
            });
        }
        match slot.wake.retry_remaining(now_ms) {
            Some(wait) => SlotAction::WaitRetry(wait),
            None => SlotAction::Dial,
        }
    }

    async fn ensure_transport(&mut self) -> TransportStep {
        if *self.shutdown_rx.borrow() || self.weak_client.strong_count() == 0 {
            return TransportStep::Exit;
        }
        let action = {
            let Some(rc) = self.weak_client.upgrade() else {
                return TransportStep::Exit;
            };
            self.inspect_slot(&rc)
        };
        match action {
            SlotAction::Exit => TransportStep::Exit,
            SlotAction::WaitPaused => match self.wait_for_wake().await {
                WaitOutcome::Shutdown => TransportStep::Exit,
                WaitOutcome::Woken | WaitOutcome::Elapsed => TransportStep::Retry,
            },
            SlotAction::WaitRetry(wait) => {
                tokio::select! {
                    biased;
                    _ = self.shutdown_rx.changed() => TransportStep::Exit,
                    _ = self.notify.notified() => TransportStep::Retry,
                    _ = tokio::time::sleep(wait) => TransportStep::Retry,
                }
            }
            SlotAction::Connected(conn) => TransportStep::Ready(conn),
            SlotAction::Dial => self.dial_transport().await,
        }
    }

    async fn dial_transport(&mut self) -> TransportStep {
        let connect_res = {
            let Some(rc) = self.weak_client.upgrade() else {
                return TransportStep::Exit;
            };
            rc.mark_slot_dialing(&self.host_id, self.epoch);
            match rc.connect_slot_async(&self.host_id).await {
                Ok((transport, conn_gen)) => {
                    let last_marker = rc
                        .hosts_lock()
                        .read()
                        .unwrap()
                        .get(&self.host_id)
                        .map(|s| s.cache.last_marker().clone())
                        .unwrap_or(Value::Null);
                    Ok(ConnectedTransport {
                        transport,
                        conn_gen,
                        last_marker,
                    })
                }
                Err(err) => Err(err),
            }
        };
        match connect_res {
            Ok(conn) => TransportStep::Ready(conn),
            Err(err) => {
                if !self.is_slot_current() {
                    return TransportStep::Exit;
                }
                let flow = if err.downcast_ref::<ApiMismatchError>().is_some() {
                    if self.wait_scheduled_retry(API_MISMATCH_RETRY_DELAY).await
                        == WaitOutcome::Shutdown
                    {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                } else if is_auth_error(&err)
                    || err.downcast_ref::<HostKeyMismatchError>().is_some()
                {
                    if self.wait_for_wake().await == WaitOutcome::Shutdown {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                } else {
                    self.wait_backoff_or_notify().await
                };
                match flow {
                    ControlFlow::Break(()) => TransportStep::Exit,
                    ControlFlow::Continue(()) => TransportStep::Retry,
                }
            }
        }
    }

    async fn handle_subscribe_failure(
        &mut self,
        conn_gen: u64,
        err: &anyhow::Error,
    ) -> ControlFlow<()> {
        let is_auth = is_auth_error(err);
        let Some(rc) = self.weak_client.upgrade() else {
            return ControlFlow::Break(());
        };
        self.disconnect_slot(&rc, conn_gen, err.to_string(), is_auth);
        drop(rc);
        if is_auth {
            match self.wait_for_wake().await {
                WaitOutcome::Shutdown => ControlFlow::Break(()),
                WaitOutcome::Woken => {
                    self.reset_backoff();
                    ControlFlow::Continue(())
                }
                WaitOutcome::Elapsed => ControlFlow::Continue(()),
            }
        } else {
            self.wait_backoff_or_notify().await
        }
    }

    async fn run_legacy_poll_loop(
        &mut self,
        conn_gen: u64,
        transport: &Arc<ClientTransport>,
    ) -> ControlFlow<()> {
        while self.is_active_session(conn_gen) {
            tokio::select! {
                biased;
                _ = self.shutdown_rx.changed() => return ControlFlow::Break(()),
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep(LEGACY_POLL_INTERVAL) => {}
            }
            if !self.is_active_session(conn_gen) {
                break;
            }
            let Some(rc) = self.weak_client.upgrade() else {
                return ControlFlow::Break(());
            };
            let drained = rc.drain_outbox_async(&self.host_id).await;
            if let Ok(ref rep) = drained {
                if rep.aborted_by_connection {
                    break;
                }
                if rep.applied > 0 || rep.conflicts > 0 || rep.failed > 0 {
                    continue;
                }
            }
            if let Err(err) = rc
                .refresh_host_now_async(&self.host_id, transport, None, None, None)
                .await
                && self.disconnect_if_fatal(&rc, conn_gen, &err)
            {
                break;
            }
        }
        ControlFlow::Continue(())
    }

    async fn run(&mut self) {
        loop {
            let conn = match self.ensure_transport().await {
                TransportStep::Ready(conn) => conn,
                TransportStep::Retry => continue,
                TransportStep::Exit => return,
            };

            if let Some(rc) = self.weak_client.upgrade() {
                let _ = rc.drain_outbox_async(&self.host_id).await;
            } else {
                return;
            }

            let sub_res = tokio::select! {
                biased;
                _ = self.shutdown_rx.changed() => return,
                res = open_async_subscribe(
                    &conn.transport,
                    &conn.last_marker["revision"],
                    SUBSCRIBE_TOPICS,
                    Some(15_000),
                ) => res,
            };
            match sub_res {
                Ok((stream, handshake)) => {
                    self.reset_backoff();
                    let mut session = ActivePushSession {
                        supervisor: self,
                        transport: conn.transport,
                        conn_gen: conn.conn_gen,
                        pending: None,
                    };
                    if session.run(stream, handshake).await == SessionExit::Shutdown {
                        return;
                    }
                }
                Err(err) if is_unsupported_subscribe_error(&err) => {
                    self.reset_backoff();
                    if self
                        .run_legacy_poll_loop(conn.conn_gen, &conn.transport)
                        .await
                        .is_break()
                    {
                        return;
                    }
                }
                Err(err) => {
                    if self
                        .handle_subscribe_failure(conn.conn_gen, &err)
                        .await
                        .is_break()
                    {
                        return;
                    }
                }
            }
        }
    }
}

struct ActivePushSession<'a> {
    supervisor: &'a mut HostSupervisor,
    transport: Arc<ClientTransport>,
    conn_gen: u64,
    pending: Option<PendingRefresh>,
}

impl<'a> ActivePushSession<'a> {
    fn activate_stream(
        &self,
        rc: &MultiHostClient,
        hb_timeout_ms: u64,
        handshake: &SubscribeHandshake,
    ) {
        let now_ms = rc.now_ms();
        let reads_on_reconnect = {
            let mut guard = rc.hosts_lock().write().unwrap();
            if let Some(slot) = guard.get_mut(&self.supervisor.host_id)
                && slot
                    .conn
                    .activate_push_stream(self.conn_gen, now_ms, hb_timeout_ms)
            {
                if !handshake.changed {
                    slot.cache.seed_initial_marker(&handshake.marker);
                }
                Some(slot.sync.reads_arc())
            } else {
                None
            }
        };
        if let Some(reads) = reads_on_reconnect {
            let _ = reads
                .lock()
                .unwrap()
                .invalidate_active_orchestration_chat_threads();
        }
    }

    async fn run_initial_catchup(
        &mut self,
        rc: &MultiHostClient,
        marker: &Value,
    ) -> ControlFlow<()> {
        let drained = rc.drain_outbox_async(&self.supervisor.host_id).await;
        if let Ok(ref rep) = drained
            && rep.aborted_by_connection
        {
            return ControlFlow::Break(());
        }
        let already_refreshed = drained
            .as_ref()
            .is_ok_and(|rep| rep.applied > 0 || rep.conflicts > 0 || rep.failed > 0);
        if !already_refreshed
            && let Err(err) = rc
                .refresh_host_now_async(
                    &self.supervisor.host_id,
                    &self.transport,
                    None,
                    None,
                    Some(marker),
                )
                .await
        {
            if self.supervisor.disconnect_if_fatal(rc, self.conn_gen, &err) {
                return ControlFlow::Break(());
            }
            self.pending = PendingRefresh::seed_retry(
                "resync",
                None,
                marker.clone(),
                &err,
                tokio::time::Instant::now(),
            );
        }
        ControlFlow::Continue(())
    }

    fn handle_control_msg(
        &mut self,
        rc: &MultiHostClient,
        ctrl_msg: Option<PushControlMsg>,
    ) -> ControlFlow<()> {
        match ctrl_msg {
            Some(PushControlMsg::StateChanged {
                topic,
                card_id,
                marker,
            }) => {
                let rev = &marker["revision"];
                let same_marker = {
                    let guard = rc.hosts_lock().read().unwrap();
                    guard
                        .get(&self.supervisor.host_id)
                        .is_some_and(|s| s.cache.is_cursor_covered(topic, rev))
                };
                if !same_marker {
                    PendingRefresh::schedule_push(
                        &mut self.pending,
                        topic,
                        card_id,
                        marker,
                        tokio::time::Instant::now(),
                    );
                }
                ControlFlow::Continue(())
            }
            Some(PushControlMsg::FlushReadCache) => {
                rc.flush_read_cache(&self.supervisor.host_id);
                ControlFlow::Continue(())
            }
            Some(PushControlMsg::Closed {
                reason,
                is_auth,
                heartbeat_timeout,
            }) => {
                if heartbeat_timeout
                    && let Some(slot) = rc
                        .hosts_lock()
                        .write()
                        .unwrap()
                        .get_mut(&self.supervisor.host_id)
                {
                    slot.conn.record_heartbeat_timeout(self.conn_gen);
                }
                self.supervisor
                    .disconnect_slot(rc, self.conn_gen, reason, is_auth);
                ControlFlow::Break(())
            }
            None => {
                self.supervisor.disconnect_slot(
                    rc,
                    self.conn_gen,
                    "Push reader closed unexpectedly".into(),
                    false,
                );
                ControlFlow::Break(())
            }
        }
    }

    fn clear_unversioned_pending(&mut self) {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.latest_marker["revision"].is_null())
        {
            self.pending = None;
        }
    }

    async fn handle_wake_notify(&mut self, rc: &MultiHostClient) -> ControlFlow<()> {
        let (still_valid, wake_flags) = {
            let guard = rc.hosts_lock().read().unwrap();
            guard
                .get(&self.supervisor.host_id)
                .map(|s| {
                    let valid = s.is_active_session(self.supervisor.epoch, self.conn_gen);
                    let flags = if valid {
                        s.wake.take_flags()
                    } else {
                        WakeFlags::NONE
                    };
                    (valid, flags)
                })
                .unwrap_or((false, WakeFlags::NONE))
        };
        if !still_valid {
            return ControlFlow::Break(());
        }
        // Drain ready outbox ops BEFORE running a full `app.state` refresh so
        // offline/queued mutations replay without stalling behind an extra WAN RTT.
        let drained = rc.drain_outbox_async(&self.supervisor.host_id).await;
        if let Ok(ref rep) = drained {
            if rep.aborted_by_connection {
                return ControlFlow::Break(());
            }
            if rep.applied > 0 || rep.conflicts > 0 || rep.failed > 0 {
                self.clear_unversioned_pending();
                return ControlFlow::Continue(());
            }
            if !wake_flags.contains(WakeFlags::EXPLICIT_REFRESH) && rep.deferred > 0 {
                let skip_refresh = {
                    let guard = rc.hosts_lock().read().unwrap();
                    guard.get(&self.supervisor.host_id).is_some_and(|s| {
                        s.conn.is_live_push_session(self.conn_gen)
                            && !s.wake.take_flag(WakeFlags::EXPLICIT_REFRESH)
                    })
                };
                if skip_refresh {
                    return ControlFlow::Continue(());
                }
            }
        }
        match rc
            .refresh_host_now_async(&self.supervisor.host_id, &self.transport, None, None, None)
            .await
        {
            Ok(_) => {
                self.clear_unversioned_pending();
                ControlFlow::Continue(())
            }
            Err(err) if self.supervisor.disconnect_if_fatal(rc, self.conn_gen, &err) => {
                ControlFlow::Break(())
            }
            Err(err) => {
                let now_i = tokio::time::Instant::now();
                self.pending = match self.pending.take() {
                    Some(existing) => existing.requeue_after_error(&err, now_i),
                    None => {
                        PendingRefresh::seed_retry("application", None, Value::Null, &err, now_i)
                    }
                };
                ControlFlow::Continue(())
            }
        }
    }

    async fn handle_due_refresh(
        &mut self,
        rc: &MultiHostClient,
        p: PendingRefresh,
    ) -> ControlFlow<()> {
        let (still_active, already_fetched, can_use_runtime) = {
            let guard = rc.hosts_lock().read().unwrap();
            let Some(slot) = guard.get(&self.supervisor.host_id) else {
                return ControlFlow::Break(());
            };
            let active = slot.is_active_session(self.supervisor.epoch, self.conn_gen);
            let rev = &p.latest_marker["revision"];
            let up_to_date = slot.cache.is_cursor_covered(p.topic, rev);
            let can_runtime = slot.cache.can_apply_runtime_delta(p.topic);
            (active, up_to_date, can_runtime)
        };
        if !still_active {
            return ControlFlow::Break(());
        }
        if already_fetched {
            return ControlFlow::Continue(());
        }
        let refresh_res: Result<()> = if can_use_runtime {
            rc.refresh_host_runtime_async(
                &self.supervisor.host_id,
                &self.transport,
                p.topic,
                p.card_id.clone(),
                &p.latest_marker,
            )
            .await
        } else {
            rc.refresh_host_now_async(
                &self.supervisor.host_id,
                &self.transport,
                Some(p.topic),
                p.card_id.clone(),
                Some(&p.latest_marker),
            )
            .await
            .map(|_| ())
        };
        if let Err(err) = refresh_res {
            if self.supervisor.disconnect_if_fatal(rc, self.conn_gen, &err) {
                return ControlFlow::Break(());
            }
            self.pending = p.requeue_after_error(&err, tokio::time::Instant::now());
        }
        ControlFlow::Continue(())
    }

    async fn run(
        &mut self,
        stream: AsyncSubscribeStream,
        handshake: SubscribeHandshake,
    ) -> SessionExit {
        let hb_timeout_ms = stream.read_timeout().as_millis() as u64;
        if let Some(rc) = self.supervisor.weak_client.upgrade() {
            self.activate_stream(&rc, hb_timeout_ms, &handshake);
        } else {
            return SessionExit::Shutdown;
        }

        // Dedicated push-reader task decoupled from `refresh_host_now_async` and
        // `drain_outbox_async` so `PushFrame::ChatDelta` and heartbeats are NEVER
        // head-of-line blocked behind multi-second WAN RPCs or disk I/O.
        let (mut ctrl_rx, _push_reader_guard) = PushReaderGuard::spawn(
            Weak::clone(&self.supervisor.weak_client),
            self.supervisor.host_id.clone(),
            self.conn_gen,
            stream,
            self.supervisor.shutdown_rx.clone(),
        );

        if handshake.changed {
            let Some(rc) = self.supervisor.weak_client.upgrade() else {
                return SessionExit::Shutdown;
            };
            if self
                .run_initial_catchup(&rc, &handshake.marker)
                .await
                .is_break()
            {
                return SessionExit::Disconnected;
            }
        }

        loop {
            {
                let Some(rc) = self.supervisor.weak_client.upgrade() else {
                    return SessionExit::Shutdown;
                };
                if !rc.is_active_host_session(
                    &self.supervisor.host_id,
                    self.supervisor.epoch,
                    self.conn_gen,
                ) {
                    return SessionExit::Disconnected;
                }
            }

            tokio::select! {
                biased;
                _ = self.supervisor.shutdown_rx.changed() => return SessionExit::Shutdown,
                ctrl_msg = ctrl_rx.recv() => {
                    let Some(rc) = self.supervisor.weak_client.upgrade() else {
                        return SessionExit::Shutdown;
                    };
                    if self.handle_control_msg(&rc, ctrl_msg).is_break() {
                        return SessionExit::Disconnected;
                    }
                }
                _ = self.supervisor.notify.notified() => {
                    let Some(rc) = self.supervisor.weak_client.upgrade() else {
                        return SessionExit::Shutdown;
                    };
                    if self.handle_wake_notify(&rc).await.is_break() {
                        return SessionExit::Disconnected;
                    }
                }
                _ = async {
                    match self.pending.as_ref() {
                        Some(p) => tokio::time::sleep_until(p.deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let Some(p) = self.pending.take() else {
                        continue;
                    };
                    let Some(rc) = self.supervisor.weak_client.upgrade() else {
                        return SessionExit::Shutdown;
                    };
                    if self.handle_due_refresh(&rc, p).await.is_break() {
                        return SessionExit::Disconnected;
                    }
                }
            }
        }
    }
}

/// Supervises a single remote host's connection lifecycle, push subscription, outbox drain,
/// and debounced snapshot/runtime refresh loop.
pub(crate) async fn host_supervisor_task(
    weak_client: Weak<MultiHostClient>,
    host_id: String,
    epoch: u64,
    notify: Arc<Notify>,
    shutdown_rx: watch::Receiver<bool>,
) {
    HostSupervisor {
        weak_client,
        host_id,
        epoch,
        notify,
        shutdown_rx,
        backoff: INITIAL_BACKOFF,
        reconnect_attempt: 0,
    }
    .run()
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use serde_json::json;

    #[test]
    fn merge_push_topic_preserves_durable_github_and_resync_precedence() {
        assert_eq!(merge_push_topic("terminals", "reclaim"), "reclaim");
        assert_eq!(merge_push_topic("reclaim", "terminals"), "terminals");
        assert_eq!(merge_push_topic("application", "terminals"), "application");
        assert_eq!(merge_push_topic("application", "reclaim"), "application");
        assert_eq!(merge_push_topic("terminals", "application"), "application");
        assert_eq!(merge_push_topic("github", "application"), "github");
        assert_eq!(merge_push_topic("terminals", "github"), "github");
        assert_eq!(merge_push_topic("github", "resync"), "resync");
        assert_eq!(merge_push_topic("resync", "terminals"), "resync");
    }

    #[test]
    fn push_refresh_retry_state_machine_and_backoff_bounds() {
        assert_eq!(push_refresh_retry_delay_ms(0), 200);
        assert_eq!(push_refresh_retry_delay_ms(1), 200);
        assert_eq!(push_refresh_retry_delay_ms(2), 400);
        assert_eq!(push_refresh_retry_delay_ms(3), 800);
        assert_eq!(push_refresh_retry_delay_ms(4), 1_600);
        assert_eq!(push_refresh_retry_delay_ms(5), 2_000);
        assert_eq!(push_refresh_retry_delay_ms(u32::MAX), 2_000);

        let t0 = tokio::time::Instant::now();
        let mut pending: Option<PendingRefresh> = None;

        // Initial push schedules debounce at +30ms (max +100ms).
        PendingRefresh::schedule_push(
            &mut pending,
            "application",
            Some("c-1".into()),
            json!({"revision": ["srv", "i1", 2, 2, 0], "github_revision": 0}),
            t0,
        );
        let p = pending.as_ref().unwrap();
        assert_eq!(p.deadline, t0 + PUSH_DEBOUNCE);
        assert_eq!(p.max_deadline, t0 + PUSH_MAX_DEBOUNCE);
        assert_eq!(p.retry_attempts, 0);

        // Transient SQLITE_BUSY re-queues with bounded exponential backoff and keeps retrying
        // past the non-storage retry cap while connected.
        let busy_err =
            anyhow!("injected SQLITE_BUSY fault: Error code 5: The database file is locked");
        let mut cur = pending.take().unwrap();
        let mut now = t0 + PUSH_DEBOUNCE;
        let expected_delays = [
            200, 400, 800, 1_600, 2_000, 2_000, 2_000, 2_000, 2_000, 2_000,
        ];
        for (idx, expected_ms) in expected_delays.iter().enumerate() {
            cur = cur
                .requeue_after_error(&busy_err, now)
                .expect("transient storage error must keep re-scheduling");
            assert_eq!(cur.retry_attempts, (idx + 1) as u32);
            assert_eq!(cur.deadline, now + Duration::from_millis(*expected_ms));
            now = cur.deadline;
        }

        // A newer push frame arriving during backoff merges topic/marker WITHOUT resetting the
        // backoff deadline back to 30ms (prevents busy-spinning during a fault storm).
        let backoff_deadline = cur.deadline;
        let mut backed_off = Some(cur);
        PendingRefresh::schedule_push(
            &mut backed_off,
            "github",
            Some("c-2".into()),
            json!({"revision": ["srv", "i1", 5, 5, 0], "github_revision": 1}),
            now - Duration::from_millis(500),
        );
        let merged = backed_off.unwrap();
        assert_eq!(merged.topic, "github");
        assert_eq!(merged.card_id, None);
        assert_eq!(
            merged.latest_marker["revision"],
            json!(["srv", "i1", 5, 5, 0])
        );
        assert_eq!(merged.deadline, backoff_deadline);

        // Non-storage RPC errors also retry with bounded backoff, then cap cleanly.
        let generic_err = anyhow!("temporary internal rpc error");
        let mut generic = PendingRefresh::seed_retry(
            "application",
            None,
            json!({"revision": ["srv", "i1", 6, 6, 0], "github_revision": 0}),
            &generic_err,
            t0,
        )
        .expect("first retry scheduled");
        assert_eq!(generic.retry_attempts, 1);
        for attempt in 2..=PUSH_REFRESH_MAX_NON_STORAGE_RETRIES {
            let next_now = generic.deadline;
            generic = generic
                .requeue_after_error(&generic_err, next_now)
                .expect("within non-storage retry cap");
            assert_eq!(generic.retry_attempts, attempt);
        }
        let final_now = generic.deadline;
        assert!(
            generic
                .requeue_after_error(&generic_err, final_now)
                .is_none(),
            "non-storage error must cap retries to avoid infinite loops"
        );
    }
}
