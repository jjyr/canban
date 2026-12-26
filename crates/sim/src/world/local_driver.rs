//! Simulated local host transport (`SIM_LOCAL_FRAMED_PORT`), framed JSON-RPC connection cache,
//! [`SimLocalHostDriver`] (`impl LocalHostDriver`), and client command/call handles.

use super::{SIM_LOCAL_FRAMED_PORT, SIM_PORT};
use anyhow::{Context, Result, anyhow, bail};
use canban_app_server::AppServer;
use canban_client::{LocalHostDriver, MultiHostClient};
use canban_transport::{
    ClientTransport, MAX_FRAME_BYTES, NoiseKeypair, NoiseRngFactory, TcpAuthMode,
    read_bounded_line, write_json_line_async,
};
use canban_types::{Config, RuntimeState, SchedulerSettings, Snapshot};
use serde_json::{Value, json};
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

pub(super) fn is_wire_dedup_audited_rpc(method: &str) -> bool {
    matches!(
        method,
        "app.state" | "chat.messages.list" | "timeline.list" | "card.list"
    )
}

pub(super) async fn connect_local_transport(
    client_keypair: Arc<NoiseKeypair>,
    server_pubkey: String,
    noise_rng: Arc<dyn NoiseRngFactory>,
) -> Result<Arc<ClientTransport>> {
    let addr = format!("local-server:{SIM_PORT}");
    let stream = turmoil::net::TcpStream::connect(addr.as_str())
        .await
        .map_err(|e| anyhow!("connect local-server: {e}"))?;
    let transport = ClientTransport::connect_stream_async(
        stream,
        addr,
        Some(server_pubkey),
        TcpAuthMode::Key,
        "Sim Desktop".into(),
        client_keypair.as_ref(),
        noise_rng.as_ref(),
    )
    .await
    .map_err(|e| anyhow!("local mux: {e:#}"))?;
    Ok(Arc::new(transport))
}

fn decode_framed_jsonrpc_reply(line: &str) -> Result<Value> {
    let reply: Value = serde_json::from_str(line).context("decode framed local JSON-RPC reply")?;
    if let Some(err) = reply.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("local framed RPC error");
        bail!("{msg}");
    }
    Ok(reply.get("result").cloned().unwrap_or(Value::Null))
}

struct FramedLocalConn {
    reader: tokio::io::BufReader<tokio::io::ReadHalf<turmoil::net::TcpStream>>,
    writer: tokio::io::WriteHalf<turmoil::net::TcpStream>,
    next_id: u64,
}

impl FramedLocalConn {
    async fn connect() -> Result<Self> {
        let addr = format!("local-server:{SIM_LOCAL_FRAMED_PORT}");
        let stream = turmoil::net::TcpStream::connect(addr.as_str())
            .await
            .map_err(|e| anyhow!("connect framed local-server ({addr}): {e}"))?;
        let (read_half, writer) = tokio::io::split(stream);
        Ok(Self {
            reader: tokio::io::BufReader::new(read_half),
            writer,
            next_id: 0,
        })
    }

    async fn rpc(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.next_id = self.next_id.wrapping_add(1);
        let req = json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": method,
            "params": params,
        });
        write_json_line_async(&mut self.writer, &req).await?;
        let line_opt = read_bounded_line(&mut self.reader, MAX_FRAME_BYTES).await?;
        let Some(line) = line_opt else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("Framed local AppServer closed stream during {method}"),
            )
            .into());
        };
        decode_framed_jsonrpc_reply(&line)
    }
}

pub(super) fn is_live_wire_rpc_response(c: &MultiHostClient, host_id: &str, val: &Value) -> bool {
    if val.get("offline_queued").and_then(Value::as_bool) == Some(true)
        || val.get("offline_partial").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    if host_id == "local" {
        return true;
    }
    c.host_summaries().into_iter().any(|h| {
        h.id == host_id
            && matches!(
                h.connection,
                canban_types::HostConnectionState::Connected { .. }
            )
    })
}

fn is_framed_local_read_only_rpc(method: &str) -> bool {
    matches!(
        method,
        "app.ping"
            | "app.state"
            | "runtime.state"
            | "card.list"
            | "timeline.list"
            | "chat.messages.list"
            | "schedule.list"
            | "workflow.sources"
            | "viewer.presence"
            | "review.preview"
            | "acp.runtimes.list"
            | "acp.commands.list"
            | "git.refs"
            | "bot.commands.list"
            | "bot.memory.get"
            | "bot.schedule.list"
            | "device.list"
            | "utilities.state"
            | "usage.state"
    )
}

/// Compares `[identity, state_instance, db_changes, state_revision]` while ignoring element `[4]`
/// (`observed_at`), which can advance on Herdr heartbeats without a workspace DB change.
fn revision_state_prefix(rev: &Value) -> Option<&[Value]> {
    rev.as_array().map(|arr| &arr[..arr.len().min(4)])
}

/// Compares `[identity, state_instance, state_revision]` (`rev[0]`, `rev[1]`, `rev[3]`), ignoring
/// `db_changes` (`rev[2]`, which advances on `write_silent` writes like `web_sessions::touch` that
/// intentionally emit no `StateChanged` push) and `observed_at` (`rev[4]`, Herdr heartbeats).
pub(super) fn revision_state_key(rev: &Value) -> Option<(&str, &str, u64)> {
    let arr = rev.as_array()?;
    Some((
        arr.first()?.as_str()?,
        arr.get(1)?.as_str()?,
        arr.get(3)?.as_u64()?,
    ))
}

#[derive(Clone, Default)]
struct FramedLocalCache {
    server_id: Option<String>,
    revision: Value,
    snapshot: Snapshot,
    runtime_state: RuntimeState,
    config: Config,
}

#[derive(Default)]
pub(super) struct FramedLocalState {
    pool: Mutex<Vec<(u64, FramedLocalConn)>>,
    cache: Mutex<FramedLocalCache>,
}

pub(super) struct SimLocalHostDriver {
    pub(super) home: PathBuf,
    pub(super) server_slot: Arc<Mutex<Option<Arc<AppServer>>>>,
    pub(super) server_boot_gen: Arc<AtomicU64>,
    pub(super) server_pubkey_slot: Arc<Mutex<Option<String>>>,
    pub(super) client_keypair: Arc<NoiseKeypair>,
    pub(super) noise_rng: Arc<dyn NoiseRngFactory>,
    pub(super) transport_state: Arc<Mutex<(u64, Arc<ClientTransport>)>>,
    pub(super) reconnecting: Arc<AtomicBool>,
    pub(super) framed: Option<Arc<FramedLocalState>>,
}

impl SimLocalHostDriver {
    pub(super) fn is_framed(&self) -> bool {
        self.framed.is_some()
    }

    pub(super) fn framed_cached_revision(&self) -> Option<Value> {
        self.framed
            .as_ref()
            .map(|f| f.cache.lock().unwrap().revision.clone())
    }

    pub(super) async fn refresh_transport(&self) -> Result<()> {
        let target_gen = self.server_boot_gen.load(Ordering::SeqCst);
        let pk = self
            .server_pubkey_slot
            .lock()
            .unwrap()
            .clone()
            .context("Simulated local-server pubkey unavailable")?;
        let fresh = connect_local_transport(
            Arc::clone(&self.client_keypair),
            pk,
            Arc::clone(&self.noise_rng),
        )
        .await?;
        *self.transport_state.lock().unwrap() = (target_gen, fresh);
        Ok(())
    }

    async fn call_framed_async(&self, method: &str, mut params: Value) -> Result<Value> {
        let framed = self
            .framed
            .as_ref()
            .context("framed_local_transport is disabled on SimLocalHostDriver")?;
        if let Some(obj) = params.as_object_mut() {
            obj.remove("host_id");
        }
        let target_gen = self.server_boot_gen.load(Ordering::SeqCst);
        let popped = {
            let mut pool = framed.pool.lock().unwrap();
            pool.retain(|(g, _)| *g == target_gen);
            pool.pop()
        };
        let (mut conn, reused) = match popped {
            Some((_, conn)) => (conn, true),
            None => (FramedLocalConn::connect().await?, false),
        };
        crate::trace::record_coverage_hit("transport.local_framed_rpc");
        let reply = match conn.rpc(method, &params).await {
            Ok(v) => v,
            Err(err)
                if reused
                    && err.downcast_ref::<std::io::Error>().is_some()
                    && self.server_boot_gen.load(Ordering::SeqCst) == target_gen =>
            {
                // Idle keep-alive connections are closed by `serve_local_stream` after 60s;
                // mirror `ClientTransport::call` by transparently retrying once on a fresh stream
                // when the server generation has not bounced.
                conn = FramedLocalConn::connect().await?;
                conn.rpc(method, &params).await?
            }
            Err(err) => return Err(err),
        };
        {
            let mut cache = framed.cache.lock().unwrap();
            match method {
                "config.agents.save" | "agent.setup" => {
                    if let Ok(cfg) = serde_json::from_value::<Config>(reply.clone()) {
                        cache.config = cfg;
                    }
                }
                "scheduler.configure" => {
                    if let Ok(settings) = serde_json::from_value::<SchedulerSettings>(reply.clone())
                    {
                        cache.config.scheduler = settings;
                    }
                }
                _ => {}
            }
        }
        if self.server_boot_gen.load(Ordering::SeqCst) == target_gen {
            let mut pool = framed.pool.lock().unwrap();
            if pool.len() < 4 {
                pool.push((target_gen, conn));
            }
        }
        Ok(reply)
    }

    pub(super) async fn refresh_framed_cache_async(&self) -> Result<()> {
        let Some(framed) = self.framed.as_ref() else {
            return Ok(());
        };
        let need_server_id = framed.cache.lock().unwrap().server_id.is_none();
        let ping_sid = if need_server_id {
            self.call_framed_async("app.ping", json!({}))
                .await?
                .get("server_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        let mut state = self.call_framed_async("app.state", json!({})).await?;
        let revision = state["revision"].take();
        let config: Config = serde_json::from_value(state["config"].take())?;
        let mut snapshot: Snapshot = serde_json::from_value(state["snapshot"].take())?;
        let mut rt_val = self.call_framed_async("runtime.state", json!({})).await?;
        let rt_revision = rt_val["revision"].take();
        let runtime_state: RuntimeState = serde_json::from_value(rt_val["runtime"].take())?;
        // Keep snapshot terminals/runtime aligned even if Herdr `observed_at` (`rev[4]`)
        // or chat chunk `db_changes` (`rev[2]`) advanced between `app.state` and `runtime.state`.
        snapshot.apply_runtime_state(runtime_state.clone());
        let mut cache = framed.cache.lock().unwrap();
        if let Some(sid) = ping_sid {
            cache.server_id = Some(sid);
        }
        cache.revision = if rt_revision.is_null() {
            revision
        } else {
            rt_revision
        };
        cache.config = config;
        cache.snapshot = snapshot;
        cache.runtime_state = runtime_state;
        Ok(())
    }

    async fn refresh_framed_runtime_only_async(&self) -> Result<()> {
        let Some(framed) = self.framed.as_ref() else {
            return Ok(());
        };
        let mut rt_val = self.call_framed_async("runtime.state", json!({})).await?;
        let rt_revision = rt_val["revision"].take();
        let runtime_state: RuntimeState = serde_json::from_value(rt_val["runtime"].take())?;
        let state_prefix_matches = {
            let cache = framed.cache.lock().unwrap();
            revision_state_prefix(&rt_revision).is_some()
                && revision_state_prefix(&cache.revision) == revision_state_prefix(&rt_revision)
        };
        if state_prefix_matches {
            let mut cache = framed.cache.lock().unwrap();
            cache.snapshot.apply_runtime_state(runtime_state.clone());
            cache.runtime_state = runtime_state;
            if !rt_revision.is_null() {
                cache.revision = rt_revision;
            }
            Ok(())
        } else {
            self.refresh_framed_cache_async().await
        }
    }

    pub(super) async fn reconnect_framed_async(&self) -> Result<()> {
        if let Some(framed) = self.framed.as_ref() {
            framed.pool.lock().unwrap().clear();
            self.refresh_framed_cache_async().await?;
        }
        Ok(())
    }

    /// Executes a framed local RPC asynchronously over real `turmoil::net::TcpStream`
    /// (`SIM_LOCAL_FRAMED_PORT`), keeping the client's framed cache and entity routing consistent.
    pub(super) async fn execute_framed_local_rpc(
        &self,
        c: &Arc<MultiHostClient>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let is_notifications_fanout = method == "notifications.read_all"
            && params["host_id"].is_null()
            && params["project_id"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty());
        if is_notifications_fanout {
            let local_res = self.call_framed_async(method, params.clone()).await?;
            let _ = self.refresh_framed_cache_async().await;
            let remote_hosts: Vec<String> = c
                .host_summaries()
                .into_iter()
                .filter(|s| s.id != "local" && s.is_connected())
                .map(|s| s.id)
                .collect();
            for hid in remote_hosts {
                let mut remote_params = params.clone();
                if let Some(obj) = remote_params.as_object_mut() {
                    obj.insert("host_id".to_owned(), json!(hid));
                } else {
                    remote_params = json!({ "host_id": hid });
                }
                let _ = c.call_routed_async(method, remote_params, None).await;
            }
            return Ok(local_res);
        }

        let is_global_env = method == "env.save" && params["scope"].as_str() == Some("global");
        let val = self.call_framed_async(method, params).await?;
        if !is_framed_local_read_only_rpc(method) {
            let _ = self.refresh_framed_cache_async().await;
            if matches!(
                method,
                "project.create"
                    | "card.create"
                    | "chat.thread.create"
                    | "bot.create"
                    | "terminal.create"
            ) {
                let _ = c.merged_snapshot();
            }
        }
        if is_global_env {
            c.wake_all();
        }
        Ok(val)
    }

    /// Executes a fan-out `call_all_hosts` asynchronously with `"local"` routed over real
    /// `turmoil::net::TcpStream` (`SIM_LOCAL_FRAMED_PORT`) and all connected remotes routed over
    /// their real `ClientTransport` sessions.
    pub(super) async fn execute_framed_call_all_hosts(
        &self,
        c: &Arc<MultiHostClient>,
        method: &str,
        params: Value,
    ) -> Vec<(String, Result<Value>)> {
        let local_res = match self.call_framed_async(method, params.clone()).await {
            Ok(val) => {
                if !is_framed_local_read_only_rpc(method) {
                    let _ = self.refresh_framed_cache_async().await;
                }
                Ok(val)
            }
            Err(err) => Err(err),
        };
        let mut out = vec![("local".to_owned(), local_res)];
        let mut remote_hosts: Vec<String> = c
            .host_summaries()
            .into_iter()
            .filter(|s| s.id != "local" && s.is_connected())
            .map(|s| s.id)
            .collect();
        remote_hosts.sort();
        for hid in remote_hosts {
            let mut remote_params = params.clone();
            if let Some(obj) = remote_params.as_object_mut() {
                obj.insert("host_id".to_owned(), json!(hid));
            } else {
                remote_params = json!({ "host_id": hid });
            }
            let res = c.call_routed_async(method, remote_params, None).await;
            out.push((hid, res));
        }
        out
    }
}

pub(super) async fn run_framed_local_watcher(
    weak_client: std::sync::Weak<MultiHostClient>,
    driver: Arc<SimLocalHostDriver>,
) {
    let mut last_cursor = Value::Null;
    loop {
        if weak_client.strong_count() == 0 {
            return;
        }
        let addr = format!("local-server:{SIM_LOCAL_FRAMED_PORT}");
        let Ok(stream) = turmoil::net::TcpStream::connect(addr.as_str()).await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let (read_half, mut writer) = tokio::io::split(stream);
        let mut reader = tokio::io::BufReader::new(read_half);
        let sub_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "app.subscribe",
            "params": {
                "after": last_cursor,
                "topics": ["snapshot", "herdr"],
                "heartbeat_ms": 15_000,
            }
        });
        if write_json_line_async(&mut writer, &sub_req).await.is_err() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        let Ok(Some(hs_line)) = read_bounded_line(&mut reader, MAX_FRAME_BYTES).await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        if let Ok(hs) = decode_framed_jsonrpc_reply(&hs_line) {
            let changed = hs["changed"].as_bool().unwrap_or(false);
            let hs_rev = &hs["revision"];
            let cache_stale = !hs_rev.is_null()
                && driver
                    .framed_cached_revision()
                    .as_ref()
                    .and_then(revision_state_prefix)
                    != revision_state_prefix(hs_rev);
            if (changed || cache_stale) && driver.refresh_framed_cache_async().await.is_err() {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            if !hs_rev.is_null() {
                last_cursor = hs_rev.clone();
            }
        } else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        const FRAMED_LOCAL_PUSH_DEBOUNCE: Duration = Duration::from_millis(60);
        const FRAMED_LOCAL_PUSH_MAX_DEBOUNCE: Duration = Duration::from_millis(180);
        const FRAMED_LOCAL_RETRY_BACKOFF: Duration = Duration::from_millis(200);

        let mut pending_cursor: Option<Value> = None;
        let mut pending_herdr = false;
        let mut debounce_deadline: Option<tokio::time::Instant> = None;
        let mut max_deadline: Option<tokio::time::Instant> = None;
        loop {
            if weak_client.strong_count() == 0 {
                return;
            }
            let read_timeout = if let Some(dl) = debounce_deadline {
                dl.saturating_duration_since(tokio::time::Instant::now())
            } else {
                Duration::from_secs(45)
            };
            match tokio::time::timeout(
                read_timeout,
                read_bounded_line(&mut reader, MAX_FRAME_BYTES),
            )
            .await
            {
                Ok(Ok(Some(first_line))) => {
                    // Drain any already-buffered push lines in one batch so multi-event mutations
                    // coalesce cleanly into a single debounced framed `app.state` refresh.
                    let mut latest_cursor = Value::Null;
                    let mut saw_herdr = false;
                    let mut process_line = |line: &str| {
                        if let Ok(msg) = serde_json::from_str::<Value>(line)
                            && msg.get("method").and_then(Value::as_str) == Some("event")
                        {
                            let ev_cursor = &msg["params"]["revision"];
                            if !ev_cursor.is_null() {
                                latest_cursor = ev_cursor.clone();
                            }
                            if msg["params"]["topic"].as_str() == Some("herdr") {
                                saw_herdr = true;
                            }
                        }
                    };
                    process_line(&first_line);
                    while !reader.buffer().is_empty() {
                        match read_bounded_line(&mut reader, MAX_FRAME_BYTES).await {
                            Ok(Some(extra)) => process_line(&extra),
                            _ => break,
                        }
                    }
                    let now = tokio::time::Instant::now();
                    if !latest_cursor.is_null() && latest_cursor != last_cursor {
                        let already_cached = driver
                            .framed_cached_revision()
                            .as_ref()
                            .and_then(revision_state_prefix)
                            == revision_state_prefix(&latest_cursor)
                            && revision_state_prefix(&latest_cursor).is_some();
                        if already_cached {
                            last_cursor = latest_cursor;
                        } else {
                            pending_cursor = Some(latest_cursor);
                            let max_dl = *max_deadline
                                .get_or_insert_with(|| now + FRAMED_LOCAL_PUSH_MAX_DEBOUNCE);
                            debounce_deadline =
                                Some((now + FRAMED_LOCAL_PUSH_DEBOUNCE).min(max_dl));
                        }
                    }
                    if saw_herdr {
                        pending_herdr = true;
                        let max_dl = *max_deadline
                            .get_or_insert_with(|| now + FRAMED_LOCAL_PUSH_MAX_DEBOUNCE);
                        if debounce_deadline.is_none() {
                            debounce_deadline =
                                Some((now + FRAMED_LOCAL_PUSH_DEBOUNCE).min(max_dl));
                        }
                    }
                }
                Err(_) if pending_cursor.is_some() || pending_herdr => {
                    // Debounce deadline fired or retry backoff elapsed.
                    if let Some(target_cursor) = pending_cursor.clone() {
                        let already_cached = driver
                            .framed_cached_revision()
                            .as_ref()
                            .and_then(revision_state_prefix)
                            == revision_state_prefix(&target_cursor)
                            && revision_state_prefix(&target_cursor).is_some();
                        if already_cached || driver.refresh_framed_cache_async().await.is_ok() {
                            last_cursor = target_cursor;
                            pending_cursor = None;
                            pending_herdr = false;
                            debounce_deadline = None;
                            max_deadline = None;
                        } else {
                            debounce_deadline =
                                Some(tokio::time::Instant::now() + FRAMED_LOCAL_RETRY_BACKOFF);
                        }
                    } else if pending_herdr {
                        if driver.refresh_framed_runtime_only_async().await.is_ok() {
                            pending_herdr = false;
                            debounce_deadline = None;
                            max_deadline = None;
                        } else {
                            debounce_deadline =
                                Some(tokio::time::Instant::now() + FRAMED_LOCAL_RETRY_BACKOFF);
                        }
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    break;
                }
            }
        }
    }
}

impl LocalHostDriver for SimLocalHostDriver {
    fn home(&self) -> &Path {
        &self.home
    }

    fn endpoint_label(&self) -> String {
        if self.framed.is_some() {
            format!("turmoil://local-server:{SIM_LOCAL_FRAMED_PORT}")
        } else {
            "turmoil://local-server".into()
        }
    }

    fn server_id(&self) -> Option<String> {
        if let Some(framed) = self.framed.as_ref() {
            if self.server_slot.lock().unwrap().is_none() {
                return None;
            }
            return framed.cache.lock().unwrap().server_id.clone();
        }
        let srv = self.server_slot.lock().unwrap().clone()?;
        srv.call("app.ping", json!({}))
            .ok()?
            .get("server_id")?
            .as_str()
            .map(str::to_owned)
    }

    fn server_notice(&self) -> Option<String> {
        None
    }

    fn api_version(&self) -> u32 {
        canban_app_server::API_VERSION
    }

    fn version(&self) -> String {
        "sim".into()
    }

    fn platform(&self) -> String {
        "sim".into()
    }

    fn transport(&self) -> Arc<ClientTransport> {
        let (connected_gen, current) = {
            let guard = self.transport_state.lock().unwrap();
            (guard.0, Arc::clone(&guard.1))
        };
        let cur_gen = self.server_boot_gen.load(Ordering::SeqCst);
        if connected_gen != cur_gen
            && self.server_slot.lock().unwrap().is_some()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
            && !self.reconnecting.swap(true, Ordering::SeqCst)
        {
            let server_boot_gen = Arc::clone(&self.server_boot_gen);
            let server_pubkey_slot = Arc::clone(&self.server_pubkey_slot);
            let client_keypair = Arc::clone(&self.client_keypair);
            let noise_rng = Arc::clone(&self.noise_rng);
            let transport_state = Arc::clone(&self.transport_state);
            let reconnecting = Arc::clone(&self.reconnecting);
            rt.spawn(async move {
                struct ResetFlag(Arc<AtomicBool>);
                impl Drop for ResetFlag {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::SeqCst);
                    }
                }
                let _reset = ResetFlag(reconnecting);
                let target_gen = server_boot_gen.load(Ordering::SeqCst);
                let Some(pk) = server_pubkey_slot.lock().unwrap().clone() else {
                    return;
                };
                if let Ok(fresh) = connect_local_transport(client_keypair, pk, noise_rng).await {
                    *transport_state.lock().unwrap() = (target_gen, fresh);
                }
            });
        }
        current
    }

    fn connect_push_transport<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Arc<ClientTransport>>> + Send + 'a>> {
        Box::pin(async move {
            let (connected_gen, current) = {
                let guard = self.transport_state.lock().unwrap();
                (guard.0, Arc::clone(&guard.1))
            };
            let cur_gen = self.server_boot_gen.load(Ordering::SeqCst);
            if connected_gen != cur_gen {
                if self.server_slot.lock().unwrap().is_none() {
                    bail!("Simulated local AppServer is crashed");
                }
                self.refresh_transport().await?;
                return Ok(Arc::clone(&self.transport_state.lock().unwrap().1));
            }
            Ok(current)
        })
    }

    fn call(&self, method: &str, params: Value) -> Result<Value> {
        if self.framed.is_some() {
            bail!(
                "SimLocalHostDriver::call({method}) is forbidden when framed_local_transport is enabled: route local RPCs asynchronously over turmoil::net::TcpStream (SIM_LOCAL_FRAMED_PORT)"
            );
        }
        let srv = self
            .server_slot
            .lock()
            .unwrap()
            .clone()
            .context("Simulated local AppServer is crashed")?;
        srv.call(method, params)
    }

    fn snapshot(&self) -> Result<Snapshot> {
        if let Some(framed) = self.framed.as_ref() {
            if self.server_slot.lock().unwrap().is_none() {
                bail!("Simulated local AppServer is crashed");
            }
            return Ok(framed.cache.lock().unwrap().snapshot.clone());
        }
        let srv = self
            .server_slot
            .lock()
            .unwrap()
            .clone()
            .context("Simulated local AppServer is crashed")?;
        srv.snapshot()
    }

    fn runtime_state(&self) -> Result<RuntimeState> {
        if let Some(framed) = self.framed.as_ref() {
            if self.server_slot.lock().unwrap().is_none() {
                bail!("Simulated local AppServer is crashed");
            }
            return Ok(framed.cache.lock().unwrap().runtime_state.clone());
        }
        let srv = self
            .server_slot
            .lock()
            .unwrap()
            .clone()
            .context("Simulated local AppServer is crashed")?;
        srv.runtime_state()
    }

    fn config(&self) -> Config {
        if let Some(framed) = self.framed.as_ref() {
            return framed.cache.lock().unwrap().config.clone();
        }
        self.server_slot
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.config())
            .unwrap_or_default()
    }
}

pub(super) type ClientTaskFn =
    Box<dyn FnOnce(Arc<MultiHostClient>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

pub(super) struct ClientCommand {
    pub(super) run: ClientTaskFn,
}

/// Cloneable dispatcher that lets background UI worker threads (e.g. `SimUiBackend`) route
/// `"local"` framed RPCs onto the simulated client's Turmoil task over real
/// `turmoil::net::TcpStream` (`SIM_LOCAL_FRAMED_PORT`) without any OS-thread `tokio::io::duplex`
/// fallback.
#[derive(Clone)]
pub struct SimClientLocalDispatcher {
    pub(super) cmd_tx: Arc<Mutex<Option<mpsc::UnboundedSender<ClientCommand>>>>,
    pub(super) local_driver: Arc<Mutex<Option<Arc<SimLocalHostDriver>>>>,
}

impl SimClientLocalDispatcher {
    pub fn is_framed(&self) -> bool {
        self.local_driver
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|d| d.is_framed())
    }

    pub fn call_local_blocking(&self, method: &str, params: Value) -> Result<Value> {
        let tx = self
            .cmd_tx
            .lock()
            .unwrap()
            .clone()
            .context("Simulated client command channel is closed")?;
        let driver = self
            .local_driver
            .lock()
            .unwrap()
            .clone()
            .filter(|d| d.is_framed())
            .context("Framed local driver unavailable")?;
        let m = method.to_owned();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        tx.send(ClientCommand {
            run: Box::new(move |c| {
                Box::pin(async move {
                    let res = driver.execute_framed_local_rpc(&c, &m, params).await;
                    let _ = reply_tx.send(res);
                })
            }),
        })
        .map_err(|_| anyhow!("Simulated client command channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("Framed local RPC '{method}' reply channel dropped"))?
    }

    pub fn call_all_hosts_blocking(
        &self,
        method: &str,
        params: Value,
    ) -> Vec<(String, Result<Value>)> {
        let Some(tx) = self.cmd_tx.lock().unwrap().clone() else {
            return vec![(
                "local".to_owned(),
                Err(anyhow!("Simulated client command channel is closed")),
            )];
        };
        let Some(driver) = self
            .local_driver
            .lock()
            .unwrap()
            .clone()
            .filter(|d| d.is_framed())
        else {
            return vec![(
                "local".to_owned(),
                Err(anyhow!("Framed local driver unavailable")),
            )];
        };
        let m = method.to_owned();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        if tx
            .send(ClientCommand {
                run: Box::new(move |c| {
                    Box::pin(async move {
                        let res = driver.execute_framed_call_all_hosts(&c, &m, params).await;
                        let _ = reply_tx.send(res);
                    })
                }),
            })
            .is_err()
        {
            return vec![(
                "local".to_owned(),
                Err(anyhow!("Simulated client command channel closed")),
            )];
        }
        reply_rx.recv().unwrap_or_else(|_| {
            vec![(
                "local".to_owned(),
                Err(anyhow!("Framed call_all_hosts '{method}' reply dropped")),
            )]
        })
    }
}

/// Handle to an in-flight non-blocking RPC spawned via [`SimWorld::client_spawn`].
pub struct ClientCallHandle {
    pub client_id: String,
    pub method: String,
    pub(super) rx: mpsc::UnboundedReceiver<Result<Value>>,
}

impl ClientCallHandle {
    /// Non-blocking poll of the spawned RPC result.
    pub fn try_recv(&mut self) -> Option<Result<Value>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::error::TryRecvError::Empty) => None,
            Err(mpsc::error::TryRecvError::Disconnected) => Some(Err(anyhow!(
                "RPC '{}' on client '{}' cancelled (client crashed or dropped)",
                self.method,
                self.client_id
            ))),
        }
    }
}
