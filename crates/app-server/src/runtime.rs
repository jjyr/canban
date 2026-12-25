use super::*;
use canban_transport::{
    MAX_FRAME_BYTES, TransportStream, is_compression_excluded_method, read_bounded_line,
    write_json_frame_async, write_json_line_async,
};
#[cfg(test)]
use tokio::io::AsyncBufReadExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(test)]
pub(super) fn uuid_session_id() -> String {
    canban_types::uuid_v4()
}

/// Returns the production default read-only [`canban_runtimes::SwarmObservationSource`]
/// (`AgySwarmObservationSource`). DST (`crates/sim`) injects `SimSwarmSource` via
/// `ServerRuntimeEnv::swarm_observation_source` so simulations have zero host filesystem access.
pub(crate) fn default_swarm_observation_source() -> Arc<dyn canban_runtimes::SwarmObservationSource>
{
    Arc::new(canban_runtimes::AgySwarmObservationSource::new())
}

impl AppServer {
    pub fn start(self: &Arc<Self>) -> Result<Running> {
        self.start_with_listen(None)
    }

    fn run_startup_recovery(&self) -> Result<()> {
        self.store.lock().unwrap().write(|db| {
            for mut item in db.list::<TerminalEntry>()? {
                if let Some(TerminalRuntime {
                    state,
                    connection,
                    error,
                    ..
                }) = &mut item.runtime
                    && state == "starting"
                {
                    *state = "unknown".into();
                    *connection = "unavailable".into();
                    *error = Some("AppServer restarted before the launch receipt was saved; inspect Herdr before opening another terminal.".into());
                    db.save(&item)?;
                }
            }
            Ok(())
        })?;
        self.store.lock().unwrap().write(|db| {
            for mut q in db.list::<Question>()?.into_iter().filter(|q| q.state == "delivering") {
                q.state = "delivery_unknown".into();
                q.error = Some("AppServer restarted during delivery; inspect the Agent terminal before resending".into());
                let mut card: Card = db.get(&q.card_id)?;
                attention(db, &mut card, q.error.as_deref().unwrap(), self.now_ms())?;
                card.revision += 1;
                db.save(&card)?;
                db.save(&q)?;
            }
            // Interrupted transient batch integration/testing rows cannot be in progress
            // across a restart; removing them lets the merge queue retry idempotently
            // (including when git fast-forward/push already succeeded before the crash).
            for batch in db.list::<canban_types::MergeBatch>()? {
                if matches!(batch.state.as_str(), "integrating" | "testing") {
                    db.conn
                        .execute("DELETE FROM merge_batches WHERE id=?1", params![batch.id])?;
                }
            }
            Ok(())
        })?;
        let _ = self.reconcile_startup_state()?;
        if self.inline_workers {
            let _ = self.notify_interrupted_channel_replies();
        }
        Ok(())
    }

    /// Starts all background workers inside an existing caller-owned Tokio runtime (e.g. a
    /// `turmoil` simulated host runtime) without binding OS Unix/TCP sockets or spawning update threads.
    pub fn start_in_runtime(
        self: &Arc<Self>,
        handle: tokio::runtime::Handle,
    ) -> Result<SimRunning> {
        let lock = self._service_lock.try_clone()?;
        self.run_startup_recovery()?;
        *self.runtime_handle.lock().unwrap() = Some(handle.clone());
        self.start_runtime();
        self.start_github_workers();
        let weak = Arc::downgrade(self);
        let github_notify = self.github_sync_notify.clone();
        let github_stop = self.stop_receiver();
        handle.spawn(github_sync_loop(weak, github_notify, github_stop));
        self.sim_abrupt_crash.store(false, Ordering::SeqCst);
        Ok(SimRunning {
            server: self.clone(),
            _lock: lock,
            abrupt_crash: Arc::clone(&self.sim_abrupt_crash),
        })
    }

    /// Builds the server transport configuration for accepting authenticated streams (e.g. over `turmoil`).
    pub fn transport_config(&self) -> Arc<canban_transport::ServerTransportConfig> {
        let tailscale_verifier = self.tailscale_verifier_override.lock().unwrap().clone();
        Arc::new(canban_transport::ServerTransportConfig {
            home: self.home.clone(),
            server_id: self.identity.clone(),
            api_version: self.api_version(),
            server_keypair: self.server_keypair.clone(),
            noise_rng: self.noise_rng.clone(),
            device_store: self.device_store.clone(),
            pairing_codes: self.pairing_codes.clone(),
            revocations: self.device_revocations.clone(),
            active_tcp_connections: self.active_tcp_connections.clone(),
            tailscale_verifier,
            tailscale_devices: self.tailscale_devices.clone(),
        })
    }

    /// Accepts a single authenticated async byte stream (such as a `turmoil::net::TcpStream`),
    /// running the full production auth, `yamux/1`, revocation, and JSON-RPC pipeline.
    pub async fn accept_authenticated_stream<S>(
        self: Arc<Self>,
        stream: S,
        peer_addr: Option<std::net::SocketAddr>,
    ) -> Result<()>
    where
        S: canban_transport::AsyncIo + 'static,
    {
        let cfg = self.transport_config();
        let stop_rx = self.stop_receiver();
        let inline_auth = self.inline_workers;
        let weak = Arc::downgrade(&self);
        let handler = Arc::new(move |accepted: canban_transport::AcceptedStream| {
            let weak = weak.clone();
            async move {
                if let Some(server) = weak.upgrade()
                    && !server.stopped()
                {
                    let _ = serve_stream(server, accepted).await;
                }
            }
        });
        canban_transport::serve_authenticated_stream(
            stream,
            peer_addr,
            cfg,
            stop_rx,
            inline_auth,
            handler,
        )
        .await
    }

    /// Serves a single unauthenticated local framed JSON-RPC stream (matching the local Unix
    /// socket dispatcher: request/response RPCs, `app.subscribe`, and `pty.connect`) over any
    /// generic async bidirectional stream (such as `tokio::io::DuplexStream` or a simulated
    /// `turmoil::net::TcpStream`).
    pub async fn serve_local_stream<S>(self: Arc<Self>, stream: S) -> Result<()>
    where
        S: canban_transport::AsyncIo + 'static,
    {
        if self.stopped() {
            return Ok(());
        }
        let accepted = canban_transport::AcceptedStream {
            stream: canban_transport::TransportStream::boxed(stream),
            initial_request: None,
            has_pipelined_bytes: false,
            device_id: None,
            client_pubkey: None,
            compress_zstd: false,
            stop_rx: self.stop_receiver(),
        };
        serve_stream(self, accepted).await
    }

    pub fn start_with_listen(
        self: &Arc<Self>,
        override_listen: Option<ServerListenConfig>,
    ) -> Result<Running> {
        // The lock is held for the lifetime of `Running`, including socket removal on drop.
        let lock = self._service_lock.try_clone()?;
        let socket = self.endpoint();
        if socket.exists() {
            ensure!(
                UnixStream::connect(&socket).is_err(),
                "Another Canban AppServer already owns {}",
                socket.display()
            );
            std::fs::remove_file(&socket)?;
        }
        let std_unix = std::os::unix::net::UnixListener::bind(&socket)
            .context("Could not bind Canban local socket")?;
        std_unix.set_nonblocking(true)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        self.run_startup_recovery()?;

        let listen_cfg = override_listen.unwrap_or_else(|| network::load_listen_config(&self.home));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(if cfg!(test) { 2 } else { 4 })
            .enable_all()
            .thread_name("canban-app-server")
            .build()
            .context("Could not start AppServer Tokio runtime")?;
        *self.runtime_handle.lock().unwrap() = Some(runtime.handle().clone());
        {
            let _guard = runtime.enter();
            let unix_listener = tokio::net::UnixListener::from_std(std_unix)?;
            let weak_unix = Arc::downgrade(self);
            canban_transport::spawn_unix_listener(
                runtime.handle(),
                unix_listener,
                self.stop_receiver(),
                move |accepted| {
                    let weak = weak_unix.clone();
                    async move {
                        if let Some(server) = weak.upgrade()
                            && !server.stopped()
                        {
                            let _ = serve_stream(server, accepted).await;
                        }
                    }
                },
            );
        }
        let mcp_socket_path = self.spawn_mcp_socket_listener(runtime.handle())?;
        if let Err(err) = self.reconfigure_tcp_listeners(&listen_cfg) {
            self.trigger_stop();
            *self.runtime_handle.lock().unwrap() = None;
            let _ = std::fs::remove_file(&mcp_socket_path);
            return Err(err);
        }
        self.start_runtime();
        self.start_github_workers();
        self.start_update_checks();
        self.start_channel_poller(runtime.handle());
        let weak = Arc::downgrade(self);
        let github_notify = self.github_sync_notify.clone();
        let github_stop = self.stop_receiver();
        runtime.spawn(github_sync_loop(weak, github_notify, github_stop));
        Ok(Running {
            server: self.clone(),
            runtime: Some(runtime),
            socket_path: socket,
            mcp_socket_path,
            _lock: lock,
        })
    }

    /// Rebinds or stops the daemon's TCP remote-access listeners live without restarting `AppServer`.
    pub(crate) fn reconfigure_tcp_listeners(
        self: &Arc<Self>,
        listen_cfg: &canban_types::ServerListenConfig,
    ) -> Result<Vec<String>> {
        if !listen_cfg.tcp_enabled() {
            if let Some(prev) = self.tcp_listener_stop.lock().unwrap().take() {
                let _ = prev.send(true);
            }
            self.bound_tcp.lock().unwrap().clear();
            return Ok(Vec::new());
        }

        // Resolve candidate bind addresses before disturbing any active listener.
        let bind_addrs = network::resolve_bind_addrs(listen_cfg)?;
        let had_prev = if let Some(prev) = self.tcp_listener_stop.lock().unwrap().take() {
            let _ = prev.send(true);
            true
        } else {
            false
        };

        let mut std_tcp_listeners = Vec::with_capacity(bind_addrs.len());
        let mut actual_addrs = Vec::with_capacity(bind_addrs.len());
        for sa in bind_addrs {
            let mut attempt = 0_u8;
            let tcp_listener = loop {
                match std::net::TcpListener::bind(sa) {
                    Ok(listener) => break listener,
                    Err(err)
                        if had_prev
                            && err.kind() == std::io::ErrorKind::AddrInUse
                            && attempt < 25 =>
                    {
                        attempt += 1;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("Could not bind Canban TCP listener on {sa}")
                        });
                    }
                }
            };
            actual_addrs.push(tcp_listener.local_addr()?.to_string());
            tcp_listener.set_nonblocking(true)?;
            std_tcp_listeners.push(tcp_listener);
        }

        let Some(handle) = self.runtime_handle.lock().unwrap().clone() else {
            *self.bound_tcp.lock().unwrap() = actual_addrs.clone();
            return Ok(actual_addrs);
        };

        let (tcp_stop_tx, tcp_stop_rx) = tokio::sync::watch::channel(self.stopped());
        let tailscale_verifier =
            self.tailscale_verifier_override
                .lock()
                .unwrap()
                .clone()
                .or_else(|| {
                    (listen_cfg.trust_tailscale_self_enabled() && self.exec_runner.is_system())
                        .then(|| {
                            Arc::new(network::SystemTailscaleVerifier::new_with_clock(
                                self.clock.clone(),
                            ))
                                as Arc<dyn canban_transport::TailscalePeerVerifier>
                        })
                });
        let transport_cfg = Arc::new(canban_transport::ServerTransportConfig {
            home: self.home.clone(),
            server_id: self.identity.clone(),
            api_version: self.api_version(),
            server_keypair: self.server_keypair.clone(),
            noise_rng: self.noise_rng.clone(),
            device_store: self.device_store.clone(),
            pairing_codes: self.pairing_codes.clone(),
            revocations: self.device_revocations.clone(),
            active_tcp_connections: self.active_tcp_connections.clone(),
            tailscale_verifier,
            tailscale_devices: self.tailscale_devices.clone(),
        });

        {
            let _guard = handle.enter();
            for std_tcp in std_tcp_listeners {
                let tcp_listener = tokio::net::TcpListener::from_std(std_tcp)?;
                let weak_tcp = Arc::downgrade(self);
                let cfg = transport_cfg.clone();
                canban_transport::spawn_tcp_listener(
                    &handle,
                    tcp_listener,
                    cfg,
                    tcp_stop_rx.clone(),
                    move |accepted| {
                        let weak = weak_tcp.clone();
                        async move {
                            if let Some(server) = weak.upgrade()
                                && !server.stopped()
                            {
                                let _ = serve_stream(server, accepted).await;
                            }
                        }
                    },
                );
            }
        }

        *self.tcp_listener_stop.lock().unwrap() = Some(tcp_stop_tx);
        *self.bound_tcp.lock().unwrap() = actual_addrs.clone();
        Ok(actual_addrs)
    }
}

struct DeferredStopGuard(Option<Arc<AppServer>>);

impl DeferredStopGuard {
    fn trigger_now(&mut self) {
        if let Some(server) = self.0.take() {
            server.trigger_stop();
        }
    }
}

impl Drop for DeferredStopGuard {
    fn drop(&mut self) {
        self.trigger_now();
    }
}

async fn serve_stream(
    server: Arc<AppServer>,
    accepted: canban_transport::AcceptedStream,
) -> Result<()> {
    let mut initial_request = accepted.initial_request;
    let mut has_initial_pipelined = accepted.has_pipelined_bytes;
    let compress_zstd = accepted.compress_zstd;
    let mut stop_rx = accepted.stop_rx;
    let (read_half, mut writer) = tokio::io::split(accepted.stream);
    let mut reader = tokio::io::BufReader::new(read_half);
    let mut first = true;

    loop {
        if *stop_rx.borrow() || server.stopped() {
            return Ok(());
        }
        let (input, has_pipelined) = if let Some(req) = initial_request.take() {
            let pipelined = has_initial_pipelined || !reader.buffer().is_empty();
            has_initial_pipelined = false;
            (req, pipelined)
        } else {
            let read_timeout = Duration::from_secs(if first { 20 } else { 60 });
            let line_opt = tokio::select! {
                biased;
                _ = stop_rx.changed() => return Ok(()),
                res = tokio::time::timeout(read_timeout, read_bounded_line(&mut reader, MAX_FRAME_BYTES)) => {
                    match res {
                        Ok(Ok(opt)) => opt,
                        Ok(Err(e)) => return Err(e.into()),
                        Err(_) => return Ok(()),
                    }
                }
            };
            let Some(line) = line_opt else {
                return Ok(());
            };
            let parsed: Value = serde_json::from_str(&line)?;
            let pipelined = !reader.buffer().is_empty();
            (parsed, pipelined)
        };
        let id = input["id"].clone();
        let method = strp(&input, "method")?.to_owned();

        if method == "transport.mux" {
            let err_reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"transport.mux must be the first frame on a direct TCP connection"}});
            let _ = write_json_line_async(&mut writer, &err_reply).await;
            return Ok(());
        }

        if method == "pty.connect" {
            if !first {
                let err_reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"pty.connect must be the first frame on a relay socket"}});
                let _ = write_json_line_async(&mut writer, &err_reply).await;
                return Ok(());
            }
            if has_pipelined {
                let err_reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"Unexpected bytes pipelined after pty.connect"}});
                let _ = write_json_line_async(&mut writer, &err_reply).await;
                return Ok(());
            }
            let params = input["params"].clone();
            return handle_pty_connect(server, reader.into_inner(), writer, &params, stop_rx).await;
        }

        if method == "app.subscribe" {
            if server.disable_app_subscribe.load(Ordering::SeqCst) {
                server.subscribe_rejections.fetch_add(1, Ordering::SeqCst);
                let err_reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"Unknown operation: app.subscribe"}});
                let _ = write_json_line_async(&mut writer, &err_reply).await;
                return Ok(());
            }
            if !first {
                let err_reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"app.subscribe must be the first frame on a connection"}});
                let _ = write_json_line_async(&mut writer, &err_reply).await;
                return Ok(());
            }
            return handle_subscribe(
                server,
                id,
                input["params"].clone(),
                reader,
                writer,
                compress_zstd,
                stop_rx,
            )
            .await;
        }

        first = false;
        let compress_reply = compress_zstd && !is_compression_excluded_method(&method);
        let srv = server.clone();
        let params = input["params"].clone();
        let call_res = match method.as_str() {
            "agent.run.transcript" | "agent.run.control" | "acp.runtimes.list" => {
                srv.call_inner_async(&method, params, true).await
            }
            _ => {
                server
                    .run_work(move || srv.call_inner(&method, params, true))
                    .await?
            }
        };
        let (reply, mut deferred_stop) = match call_res {
            Ok((result, pending_stop)) => (
                json!({"jsonrpc":"2.0","id":id,"result":result}),
                DeferredStopGuard(pending_stop.then(|| server.clone())),
            ),
            Err(e) => (
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": canban_types::sanitize_error_message(
                            &format!("{e:#}"),
                            canban_types::MAX_ERROR_MESSAGE_BYTES,
                        ),
                    }
                }),
                DeferredStopGuard(None),
            ),
        };
        let write_res = tokio::time::timeout(
            Duration::from_secs(90),
            write_json_frame_async(&mut writer, &reply, compress_reply),
        )
        .await;
        if deferred_stop.0.is_some() {
            if matches!(write_res, Ok(Ok(_))) {
                let _ = tokio::time::timeout(Duration::from_secs(2), writer.shutdown()).await;
                let _ = tokio::time::timeout(Duration::from_millis(250), async {
                    let mut drain = [0u8; 64];
                    while let Ok(n) = reader.read(&mut drain).await {
                        if n == 0 {
                            break;
                        }
                    }
                })
                .await;
            }
            deferred_stop.trigger_now();
            let _ = write_res??;
            return Ok(());
        }
        let _ = write_res??;
        if server.stopped() {
            return Ok(());
        }
    }
}

async fn handle_subscribe(
    server: Arc<AppServer>,
    id: Value,
    params: Value,
    reader: tokio::io::BufReader<tokio::io::ReadHalf<TransportStream>>,
    writer: tokio::io::WriteHalf<TransportStream>,
    compress_zstd: bool,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let push_rx = server.subscribe_push();
    handle_subscribe_with_rx(
        server,
        id,
        params,
        reader,
        writer,
        compress_zstd,
        stop_rx,
        push_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_subscribe_with_rx<R, W>(
    server: Arc<AppServer>,
    id: Value,
    params: Value,
    mut reader: tokio::io::BufReader<R>,
    mut writer: W,
    compress_zstd: bool,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    mut push_rx: tokio::sync::broadcast::Receiver<state::PushEvent>,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    if *stop_rx.borrow() || server.stopped() {
        return Ok(());
    }
    let srv = server.clone();
    let (revision, server_id, github_revision) = server
        .run_work(move || {
            (
                srv.state_cursor(),
                srv.identity.clone(),
                srv.github_revision.load(Ordering::SeqCst),
            )
        })
        .await?;
    let changed = params["after"] != revision;
    let topics: std::collections::BTreeSet<String> = params["topics"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_else(|| std::collections::BTreeSet::from(["snapshot".to_owned()]));
    let want_snapshot = topics.is_empty() || topics.contains("snapshot");
    let want_update = topics.contains("update");
    let want_utilities = topics.contains("utilities");
    let want_usage = topics.contains("usage");
    let want_herdr = topics.contains("herdr");
    let heartbeat_ms = params["heartbeat_ms"]
        .as_u64()
        .unwrap_or(15_000)
        .clamp(50, 60_000);

    let handshake = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "subscribed": true,
            "server_id": server_id,
            "api_version": server.api_version(),
            "revision": revision,
            "changed": changed,
            "github_revision": github_revision,
            "heartbeat_ms": heartbeat_ms,
        }
    });
    tokio::time::timeout(
        Duration::from_secs(30),
        write_json_line_async(&mut writer, &handshake),
    )
    .await??;

    let mut heartbeat = tokio::time::interval(Duration::from_millis(heartbeat_ms));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut eof_buf = [0_u8; 64];

    loop {
        if *stop_rx.borrow() || server.stopped() {
            return Ok(());
        }
        let msg: Option<Value> = tokio::select! {
            biased;
            _ = stop_rx.changed() => return Ok(()),
            read_res = reader.read(&mut eof_buf) => {
                match read_res {
                    Ok(0) | Err(_) => return Ok(()),
                    Ok(_) => None,
                }
            }
            _ = heartbeat.tick() => {
                Some(json!({
                    "jsonrpc": "2.0",
                    "method": "heartbeat",
                    "params": {
                        "ts": server.now_ms(),
                        "server_id": server.identity,
                    }
                }))
            }
            ev_res = push_rx.recv() => {
                match ev_res {
                    Ok(state::PushEvent::StateChanged { seq, topic, card_id, github_revision }) => {
                        want_snapshot.then(|| json!({
                            "jsonrpc": "2.0",
                            "method": "event",
                            "params": {
                                "seq": seq,
                                "revision": server.fast_state_cursor(),
                                "topic": topic,
                                "card_id": card_id,
                                "github_revision": github_revision,
                            }
                        }))
                    }
                    Ok(state::PushEvent::UpdateChanged { seq, state }) => {
                        want_update.then(|| json!({
                            "jsonrpc": "2.0",
                            "method": "update.changed",
                            "params": {
                                "seq": seq,
                                "state": state,
                            }
                        }))
                    }
                    Ok(state::PushEvent::UtilitiesChanged { seq, state }) => {
                        want_utilities.then(|| json!({
                            "jsonrpc": "2.0",
                            "method": "utilities.changed",
                            "params": {
                                "seq": seq,
                                "state": state,
                            }
                        }))
                    }
                    Ok(state::PushEvent::UsageChanged { seq, state }) => {
                        want_usage.then(|| json!({
                            "jsonrpc": "2.0",
                            "method": "usage.changed",
                            "params": {
                                "seq": seq,
                                "state": state,
                            }
                        }))
                    }
                    Ok(state::PushEvent::HerdrInstall { seq, state }) => {
                        want_herdr.then(|| json!({
                            "jsonrpc": "2.0",
                            "method": "herdr.install",
                            "params": {
                                "seq": seq,
                                "state": state,
                            }
                        }))
                    }
                    Ok(state::PushEvent::ChatDelta {
                        seq,
                        thread_id,
                        patch,
                        message,
                    }) => want_snapshot.then(|| {
                        let mut params = serde_json::Map::new();
                        params.insert("seq".to_owned(), json!(seq));
                        params.insert("thread_id".to_owned(), json!(thread_id));
                        if let Some(patch) = patch {
                            params.insert("patch".to_owned(), patch);
                        }
                        if let Some(message) = message {
                            params.insert("message".to_owned(), message);
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "method": "chat.delta",
                            "params": Value::Object(params),
                        })
                    }),
                    Ok(state::PushEvent::OrchestrationDelta {
                        seq,
                        thread_id,
                        swarm_id,
                        run_id,
                        board_head_seq,
                    }) => want_snapshot.then(|| {
                        let mut params = serde_json::Map::new();
                        params.insert("seq".to_owned(), json!(seq));
                        params.insert("thread_id".to_owned(), json!(thread_id));
                        if let Some(swarm_id) = swarm_id {
                            params.insert("swarm_id".to_owned(), json!(swarm_id));
                        }
                        if let Some(run_id) = run_id {
                            params.insert("run_id".to_owned(), json!(run_id));
                        }
                        if let Some(board_head_seq) = board_head_seq {
                            params.insert("board_head_seq".to_owned(), json!(board_head_seq));
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "method": "orchestration.delta",
                            "params": Value::Object(params),
                        })
                    }),
                    Ok(state::PushEvent::WebSessionRevoked { seq, session_id }) => {
                        Some(json!({
                            "jsonrpc": "2.0",
                            "method": "web.session.revoked",
                            "params": {
                                "seq": seq,
                                "session_id": session_id,
                            }
                        }))
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        let seq = server.push_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        Some(json!({
                            "jsonrpc": "2.0",
                            "method": "event",
                            "params": {
                                "seq": seq,
                                "revision": server.fast_state_cursor(),
                                "topic": "resync",
                                "card_id": Value::Null,
                                "github_revision": server.github_revision.load(Ordering::SeqCst),
                                "lagged": n,
                            }
                        }))
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        };
        if let Some(frame) = msg {
            match tokio::time::timeout(
                Duration::from_secs(30),
                write_json_frame_async(&mut writer, &frame, compress_zstd),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => return Ok(()),
            }
        }
    }
}

const GITHUB_FAST_CI_INTERVAL_MS: u64 = 60_000;
const GITHUB_FAST_CI_MID_INTERVAL_MS: u64 = 180_000;
const GITHUB_FAST_CI_FAST_WINDOW_MS: u64 = 300_000;
const GITHUB_FAST_CI_MAX_WINDOW_MS: u64 = 900_000;
const GITHUB_FG_NOTIF_INTERVAL_MS: u64 = 180_000;
const GITHUB_FG_SYNC_INTERVAL_MS: u64 = 300_000;
const GITHUB_BG_SYNC_INTERVAL_MS: u64 = 900_000;
const GITHUB_IDLE_SYNC_INTERVAL_MS: u64 = 3_600_000;
const GITHUB_IDLE_NOTIF_INTERVAL_MS: u64 = 600_000;

fn is_pollable_open_pr_card(card: &Card, cached_client: Option<&canban_github::Client>) -> bool {
    if !card.active() || card.resolved() {
        return false;
    }
    if let Some(pr) = &card.pull_request {
        if pr.merged || pr.state != "open" {
            return false;
        }
        if let Some(client) = cached_client
            && pr.number > 0
            && client
                .cached::<Value>(&format!("/repos/{}/pulls/{}", pr.repository, pr.number))
                .is_some_and(|p| p["merged"] == true || p["state"].as_str() != Some("open"))
        {
            return false;
        }
        return true;
    }
    if card.is_github_pr()
        && let Some(src) = card.github_issue()
    {
        if let Some(client) = cached_client
            && client
                .cached::<Value>(&format!("/repos/{}/pulls/{}", src.repository, src.number))
                .is_some_and(|p| p["merged"] == true || p["state"].as_str() != Some("open"))
        {
            return false;
        }
        return true;
    }
    false
}

fn fast_ci_head_sha(card: &Card, cached_client: Option<&canban_github::Client>) -> Option<String> {
    if !is_pollable_open_pr_card(card, cached_client) {
        return None;
    }
    if let Some(pr) = &card.pull_request {
        if pr.number == 0 {
            return None;
        }
        let cached_state = cached_client.and_then(|client| {
            client
                .cached::<Value>(&format!(
                    "/repos/{}/pulls/{}/canban-summary",
                    pr.repository, pr.number
                ))
                .and_then(|s| s["checks"].as_str().map(str::to_owned))
        });
        let state = cached_state.as_deref().unwrap_or(pr.checks.as_str());
        if !matches!(state, "pending" | "running") {
            return None;
        }
        let sha = cached_client
            .and_then(|client| {
                client
                    .cached::<Value>(&format!("/repos/{}/pulls/{}", pr.repository, pr.number))
                    .and_then(|p| p["head"]["sha"].as_str().map(str::to_owned))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| pr.head.clone());
        return (!sha.is_empty()).then_some(sha);
    }
    if card.is_github_pr()
        && let Some(src) = card.github_issue()
        && let Some(client) = cached_client
    {
        let cached_pr =
            client.cached::<Value>(&format!("/repos/{}/pulls/{}", src.repository, src.number))?;
        let is_open = cached_pr["merged"] != true && cached_pr["state"].as_str() == Some("open");
        if !is_open {
            return None;
        }
        let is_running = client
            .cached::<Value>(&format!(
                "/repos/{}/pulls/{}/canban-summary",
                src.repository, src.number
            ))
            .and_then(|s| s["checks_summary"]["state"].as_str().map(str::to_owned))
            .is_some_and(|st| matches!(st.as_str(), "running" | "pending"));
        if !is_running {
            return None;
        }
        let sha = cached_pr["head"]["sha"].as_str().unwrap_or("").to_owned();
        return (!sha.is_empty()).then_some(sha);
    }
    None
}

async fn github_sync_loop(
    weak: std::sync::Weak<AppServer>,
    notify: Arc<tokio::sync::Notify>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut next_fg_sync_ms: u64 = 0;
    let mut next_bg_sync_ms: u64 = 0;
    let mut next_notif_ms: u64 = 0;
    let mut next_fast_pr_ms: Option<u64> = None;
    let mut fast_ci_state: std::collections::BTreeMap<String, (String, u64, u64)> =
        std::collections::BTreeMap::new();
    let mut prev_auth_state = String::new();
    while !*stop_rx.borrow() {
        let Some(server) = weak.upgrade() else {
            break;
        };
        if server.stopped() {
            break;
        }
        let home = server.home.clone();
        let inline = server.inline_workers;
        drop(server);
        if canban_updater::handoff::active(&home) {
            if !AppServer::wait_or_stop(&notify, &mut stop_rx, Some(Duration::from_millis(250)))
                .await
            {
                break;
            }
            continue;
        }
        let step_weak = weak.clone();
        let work = move || {
            let server = step_weak.upgrade()?;
            if server.stopped() {
                return None;
            }
            if server.github_transport.is_none() {
                if let Err(e) = server.github.poll() {
                    eprintln!("Canban GitHub sign-in: {e}");
                }
                let auth_state = server.github.status().state;
                if auth_state != prev_auth_state {
                    if auth_state == "connected" && !prev_auth_state.is_empty() {
                        server.github_sync_due.store(true, Ordering::SeqCst);
                        server.emit("github", None);
                    }
                    prev_auth_state = auth_state;
                }
            }
            let now_ms = server.now_ms();
            let authorizing = prev_auth_state == "authorizing";
            let mut next_fast_pr_ms = next_fast_pr_ms
                .unwrap_or_else(|| now_ms.saturating_add(GITHUB_FAST_CI_INTERVAL_MS));

            if let Some(blocked_until) = server.github_rate_limit_blocked_until(now_ms) {
                let after_ms = server.now_ms();
                let mut deadline_ms = blocked_until;
                if authorizing {
                    deadline_ms = deadline_ms.min(after_ms.saturating_add(1_000));
                }
                return Some((
                    next_fg_sync_ms,
                    next_bg_sync_ms,
                    next_notif_ms,
                    next_fast_pr_ms,
                    fast_ci_state,
                    prev_auth_state,
                    deadline_ms,
                    after_ms,
                ));
            }

            let low_budget = server.github_rate_limit_low_budget(now_ms);
            let mult: u64 = if low_budget { 2 } else { 1 };
            let has_clients = server.has_active_clients();
            let focus = server.active_focus();
            let manual_due = server.github_sync_due.swap(false, Ordering::SeqCst);

            let mut ran_fg_sync = false;
            let mut ran_bg_sync = false;
            let mut ran_notif = false;
            let mut ran_fast_pr = false;

            if manual_due {
                ran_fg_sync = true;
                ran_bg_sync = true;
                ran_notif = true;
                ran_fast_pr = true;
                fast_ci_state.clear();
                server.reconcile_project_github_bindings();
                let projects = server
                    .store
                    .lock()
                    .unwrap()
                    .db()
                    .list::<Project>()
                    .unwrap_or_default();
                for project in projects.into_iter().filter(|p| p.github.is_some()) {
                    let _ = server.queue_github_sync(&project.id, false);
                }
                server.github_refresh_queries();
                let cards = server
                    .store
                    .lock()
                    .unwrap()
                    .db()
                    .list::<Card>()
                    .unwrap_or_default();
                let cached_client = server.github_cached_client().ok();
                for c in cards
                    .into_iter()
                    .filter(|c| is_pollable_open_pr_card(c, cached_client.as_ref()))
                {
                    if server.stopped()
                        || server
                            .github_rate_limit_blocked_until(server.now_ms())
                            .is_some()
                    {
                        break;
                    }
                    let _ = server.github_pr_refresh(json!({"card_id": c.id, "_background": true}));
                }
            } else if !has_clients {
                // Tier 4 — Idle / no connected clients.
                if now_ms >= next_bg_sync_ms {
                    ran_bg_sync = true;
                    ran_notif = true;
                    server.reconcile_project_github_bindings();
                    let projects = server
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .list::<Project>()
                        .unwrap_or_default();
                    for project in projects.into_iter().filter(|p| p.github.is_some()) {
                        let _ = server.queue_github_sync(&project.id, false);
                    }
                    server.github_refresh_notification_queries();
                    let cards = server
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .list::<Card>()
                        .unwrap_or_default();
                    let cached_client = server.github_cached_client().ok();
                    for c in cards
                        .into_iter()
                        .filter(|c| is_pollable_open_pr_card(c, cached_client.as_ref()))
                    {
                        if server.stopped()
                            || server
                                .github_rate_limit_blocked_until(server.now_ms())
                                .is_some()
                        {
                            break;
                        }
                        let _ =
                            server.github_pr_refresh(json!({"card_id": c.id, "_background": true}));
                    }
                } else if now_ms >= next_notif_ms {
                    ran_notif = true;
                    server.github_refresh_notification_queries();
                }
            } else {
                // Active clients connected (3-tier schedule):
                // - Notifications: 3m (1 call covers all repos; triggers targeted PR refresh on deltas).
                // - Tier 1 (focused project): 5m regular sync + progressive fast CI (60s -> 3m -> off after 15m).
                // - Tier 2 (all non-focused projects, incl. when on Inbox/Settings): 15m regular sync, no fast CI.
                // - Tier 3 (idle / no clients): 60m fallback + 10m notifications (handled above).
                let focused_pid = focus
                    .as_ref()
                    .and_then(|(pid, focused)| focused.then_some(pid.as_str()));

                if now_ms >= next_notif_ms {
                    ran_notif = true;
                    server.github_refresh_queries();
                }

                if let Some(pid) = focused_pid
                    && now_ms >= next_fg_sync_ms
                    && server
                        .github_rate_limit_blocked_until(server.now_ms())
                        .is_none()
                {
                    ran_fg_sync = true;
                    ran_fast_pr = true;
                    let project = server.store.lock().unwrap().db().get::<Project>(pid).ok();
                    if project.as_ref().is_some_and(|p| p.github.is_some()) {
                        let _ = server.queue_github_sync(pid, false);
                    }
                    if !ran_notif {
                        ran_notif = true;
                        server.github_refresh_queries();
                    }
                    let cards = server
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .list::<Card>()
                        .unwrap_or_default();
                    let cached_client = server.github_cached_client().ok();
                    for c in cards.into_iter().filter(|c| {
                        c.project_id == pid && is_pollable_open_pr_card(c, cached_client.as_ref())
                    }) {
                        if server.stopped()
                            || server
                                .github_rate_limit_blocked_until(server.now_ms())
                                .is_some()
                        {
                            break;
                        }
                        let _ =
                            server.github_pr_refresh(json!({"card_id": c.id, "_background": true}));
                    }
                }

                if now_ms >= next_bg_sync_ms
                    && server
                        .github_rate_limit_blocked_until(server.now_ms())
                        .is_none()
                {
                    ran_bg_sync = true;
                    ran_fast_pr = true;
                    server.reconcile_project_github_bindings();
                    let projects = server
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .list::<Project>()
                        .unwrap_or_default();
                    for project in projects.into_iter().filter(|p| {
                        p.github.is_some()
                            && focused_pid.is_none_or(|pid| !ran_fg_sync || p.id != pid)
                    }) {
                        let _ = server.queue_github_sync(&project.id, false);
                    }
                    if !ran_notif {
                        ran_notif = true;
                        server.github_refresh_queries();
                    }
                    let cards = server
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .list::<Card>()
                        .unwrap_or_default();
                    let cached_client = server.github_cached_client().ok();
                    for c in cards.into_iter().filter(|c| {
                        focused_pid.is_none_or(|pid| !ran_fg_sync || c.project_id != pid)
                            && is_pollable_open_pr_card(c, cached_client.as_ref())
                    }) {
                        if server.stopped()
                            || server
                                .github_rate_limit_blocked_until(server.now_ms())
                                .is_some()
                        {
                            break;
                        }
                        let _ =
                            server.github_pr_refresh(json!({"card_id": c.id, "_background": true}));
                    }
                } else if !low_budget
                    && !ran_fast_pr
                    && now_ms >= next_fast_pr_ms
                    && let Some(pid) = focused_pid
                    && server
                        .github_rate_limit_blocked_until(server.now_ms())
                        .is_none()
                {
                    ran_fast_pr = true;
                    let cards = server
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .list::<Card>()
                        .unwrap_or_default();
                    let cached_client = server.github_cached_client().ok();
                    let mut active_fast_ids = std::collections::BTreeSet::new();
                    for c in cards.iter().filter(|c| c.project_id == pid) {
                        let Some(head_sha) = fast_ci_head_sha(c, cached_client.as_ref()) else {
                            continue;
                        };
                        active_fast_ids.insert(c.id.clone());
                        let check_now = server.now_ms();
                        let entry = fast_ci_state
                            .entry(c.id.clone())
                            .or_insert_with(|| (head_sha.clone(), check_now, check_now));
                        if entry.0 != head_sha {
                            *entry = (head_sha, check_now, check_now);
                        }
                        let elapsed = check_now.saturating_sub(entry.1);
                        if elapsed >= GITHUB_FAST_CI_MAX_WINDOW_MS {
                            continue;
                        }
                        if check_now < entry.2 {
                            continue;
                        }
                        if server.stopped()
                            || server
                                .github_rate_limit_blocked_until(server.now_ms())
                                .is_some()
                        {
                            break;
                        }
                        let _ = server.github_pr_checks_fast_refresh(&c.id);
                        let after_card = server.now_ms();
                        let step =
                            if after_card.saturating_sub(entry.1) < GITHUB_FAST_CI_FAST_WINDOW_MS {
                                GITHUB_FAST_CI_INTERVAL_MS
                            } else {
                                GITHUB_FAST_CI_MID_INTERVAL_MS
                            };
                        entry.2 = after_card.saturating_add(step);
                    }
                    fast_ci_state.retain(|id, _| active_fast_ids.contains(id));
                }
            }

            // Compute all next deadlines AFTER work completes to prevent tight 1ms overrun loops.
            let after_ms = server.now_ms();
            let fg_interval = GITHUB_FG_SYNC_INTERVAL_MS.saturating_mul(mult);
            let bg_interval = if has_clients {
                GITHUB_BG_SYNC_INTERVAL_MS.saturating_mul(mult)
            } else {
                GITHUB_IDLE_SYNC_INTERVAL_MS.saturating_mul(mult)
            };
            let notif_interval = if has_clients {
                GITHUB_FG_NOTIF_INTERVAL_MS.saturating_mul(mult)
            } else {
                GITHUB_IDLE_NOTIF_INTERVAL_MS.saturating_mul(mult)
            };

            if ran_fg_sync {
                next_fg_sync_ms = after_ms.saturating_add(fg_interval);
            }
            if ran_bg_sync {
                next_bg_sync_ms = after_ms.saturating_add(bg_interval);
            }
            if ran_notif {
                next_notif_ms = after_ms.saturating_add(notif_interval);
            }
            if ran_fast_pr {
                let earliest_due = fast_ci_state
                    .values()
                    .filter(|(_, started, _)| {
                        after_ms.saturating_sub(*started) < GITHUB_FAST_CI_MAX_WINDOW_MS
                    })
                    .map(|(_, _, next_at)| *next_at)
                    .min();
                next_fast_pr_ms = earliest_due
                    .unwrap_or_else(|| after_ms.saturating_add(GITHUB_FAST_CI_INTERVAL_MS))
                    .max(after_ms.saturating_add(GITHUB_FAST_CI_INTERVAL_MS));
            }

            let mut deadline_ms =
                if let Some(blocked_until) = server.github_rate_limit_blocked_until(after_ms) {
                    blocked_until
                } else if !has_clients {
                    next_bg_sync_ms.min(next_notif_ms)
                } else {
                    let mut d = next_bg_sync_ms.min(next_notif_ms);
                    if focus.as_ref().is_some_and(|(_, is_focused)| *is_focused) {
                        d = d.min(next_fg_sync_ms);
                        if !low_budget {
                            d = d.min(next_fast_pr_ms);
                        }
                    }
                    d
                };
            if authorizing {
                deadline_ms = deadline_ms.min(after_ms.saturating_add(1_000));
            }
            Some((
                next_fg_sync_ms,
                next_bg_sync_ms,
                next_notif_ms,
                next_fast_pr_ms,
                fast_ci_state,
                prev_auth_state,
                deadline_ms,
                after_ms,
            ))
        };
        let outcome = if inline {
            let res = work();
            tokio::task::yield_now().await;
            Ok(res)
        } else {
            tokio::task::spawn_blocking(work).await
        };
        let Ok(Some((nfg, nbg, nnot, nfp, fcs, pas, deadline_ms, after_ms))) = outcome else {
            break;
        };
        next_fg_sync_ms = nfg;
        next_bg_sync_ms = nbg;
        next_notif_ms = nnot;
        next_fast_pr_ms = Some(nfp);
        fast_ci_state = fcs;
        prev_auth_state = pas;
        let delay = Duration::from_millis(deadline_ms.saturating_sub(after_ms).max(1));
        if !AppServer::wait_or_stop(&notify, &mut stop_rx, Some(delay)).await {
            break;
        }
    }
}

fn encode_herdr_frame_into(
    buf: &mut Vec<u8>,
    channel: u32,
    kind: u8,
    payload: &[u8],
) -> Result<()> {
    ensure!(payload.len() <= 16 * 1024 * 1024, "PTY frame too large");
    buf.extend_from_slice(&channel.to_le_bytes());
    buf.push(kind);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    Ok(())
}

async fn read_herdr_frame_async<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(u32, u8, Vec<u8>)> {
    let mut header = [0u8; 9];
    reader.read_exact(&mut header).await?;
    let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
    ensure!(len <= 16 * 1024 * 1024, "Invalid PTY frame length");
    let mut body = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut body).await?;
    }
    Ok((channel, header[4], body))
}

fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let hex = s.strip_prefix('#').unwrap_or(s);
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn parse_display_facts(v: &Value) -> Option<canban_pty::stream::DisplayFacts> {
    let obj = v.as_object()?;
    let facts = canban_pty::stream::DisplayFacts {
        fg: obj
            .get("fg")
            .and_then(Value::as_str)
            .and_then(parse_hex_rgb),
        bg: obj
            .get("bg")
            .and_then(Value::as_str)
            .and_then(parse_hex_rgb),
        cursor: obj
            .get("cursor")
            .and_then(Value::as_str)
            .and_then(parse_hex_rgb),
        cell: obj.get("cell").and_then(Value::as_array).and_then(|arr| {
            let w = arr.first()?.as_u64().and_then(|n| u32::try_from(n).ok())?;
            let h = arr.get(1)?.as_u64().and_then(|n| u32::try_from(n).ok())?;
            Some((w.max(1), h.max(1)))
        }),
    };
    (!facts.is_empty()).then_some(facts)
}

async fn write_zstd_flushed<W: tokio::io::AsyncWriteExt + Unpin>(
    encoder: &mut zstd::stream::raw::Encoder<'_>,
    data: &[u8],
    out_buf: &mut [u8],
    writer: &mut W,
) -> Result<()> {
    use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
    let mut in_buf = InBuffer::around(data);
    while in_buf.pos() < in_buf.src.len() {
        let mut out = OutBuffer::around(out_buf);
        encoder.run(&mut in_buf, &mut out)?;
        if out.pos() > 0 {
            writer.write_all(out.as_slice()).await?;
        }
    }
    loop {
        let mut out = OutBuffer::around(out_buf);
        let rem = encoder.flush(&mut out)?;
        if out.pos() > 0 {
            writer.write_all(out.as_slice()).await?;
        }
        if rem == 0 {
            break;
        }
    }
    writer.flush().await?;
    Ok(())
}

enum PtyWriteCmd {
    Input(Vec<u8>),
    AutoInput(Vec<u8>),
    Resize(u16, u16),
    Focus(bool),
    Facts(canban_pty::stream::DisplayFacts),
}

fn apply_pty_write_cmd(input_writer: &canban_pty::stream::InputWriter, cmd: PtyWriteCmd) {
    match cmd {
        PtyWriteCmd::Input(data) => {
            let _ = input_writer.input(&data);
        }
        PtyWriteCmd::AutoInput(data) => {
            let _ = input_writer.automatic_input(&data);
        }
        PtyWriteCmd::Resize(cols, rows) => {
            let _ = input_writer.resize(cols, rows);
        }
        PtyWriteCmd::Focus(on) => {
            let _ = input_writer.focus(on);
        }
        PtyWriteCmd::Facts(facts) => {
            let _ = input_writer.facts(&facts);
        }
    }
}

struct PtyStreamOptions {
    channel: u32,
    want_zstd: bool,
    target: Option<(String, String)>,
    inline_workers: bool,
}

async fn stream_pty_attachment(
    attachment: canban_pty::stream::Attachment,
    mut reader: tokio::io::BufReader<tokio::io::ReadHalf<TransportStream>>,
    mut writer: tokio::io::WriteHalf<TransportStream>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    opts: PtyStreamOptions,
) -> Result<()> {
    let PtyStreamOptions {
        channel,
        want_zstd,
        target,
        inline_workers,
    } = opts;
    let input_writer = attachment.input_writer();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop_flag);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (write_tx, mut write_rx) = tokio::sync::mpsc::channel::<PtyWriteCmd>(64);
    let (reader_stop_tx, mut reader_stop_rx) = tokio::sync::watch::channel(false);

    let pty_writer = if inline_workers {
        tokio::spawn(async move {
            while let Some(cmd) = write_rx.recv().await {
                apply_pty_write_cmd(&input_writer, cmd);
                tokio::task::yield_now().await;
            }
        })
    } else {
        tokio::task::spawn_blocking(move || {
            while let Some(cmd) = write_rx.blocking_recv() {
                apply_pty_write_cmd(&input_writer, cmd);
            }
        })
    };

    let pty_reader = if inline_workers {
        tokio::spawn(async move {
            use canban_pty::stream::Event;
            while !reader_stop.load(Ordering::SeqCst) {
                match attachment.recv(Duration::ZERO) {
                    Ok(Some(Event::Data(data))) => {
                        let mut frame = Vec::with_capacity(9 + data.len());
                        if encode_herdr_frame_into(&mut frame, channel, 0, &data).is_err()
                            || out_tx.send(frame).await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(Event::Resize(cols, rows))) => {
                        let payload = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
                        let mut frame = Vec::with_capacity(13);
                        if encode_herdr_frame_into(&mut frame, channel, 3, &payload).is_err()
                            || out_tx.send(frame).await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(Event::Closed(payload))) => {
                        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
                        let mut frame = Vec::with_capacity(9 + bytes.len());
                        if encode_herdr_frame_into(&mut frame, channel, 2, &bytes).is_ok() {
                            let _ = out_tx.send(frame).await;
                        }
                        break;
                    }
                    Ok(Some(Event::Lost(_))) | Err(_) => break,
                    Ok(None) => {
                        tokio::select! {
                            biased;
                            _ = reader_stop_rx.changed() => break,
                            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                        }
                    }
                }
            }
            attachment.abort();
        })
    } else {
        tokio::task::spawn_blocking(move || {
            use canban_pty::stream::Event;
            while !reader_stop.load(Ordering::SeqCst) {
                match attachment.recv(Duration::from_millis(50)) {
                    Ok(Some(Event::Data(data))) => {
                        let mut frame = Vec::with_capacity(9 + data.len());
                        if encode_herdr_frame_into(&mut frame, channel, 0, &data).is_err()
                            || out_tx.blocking_send(frame).is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(Event::Resize(cols, rows))) => {
                        let payload = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
                        let mut frame = Vec::with_capacity(13);
                        if encode_herdr_frame_into(&mut frame, channel, 3, &payload).is_err()
                            || out_tx.blocking_send(frame).is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(Event::Closed(payload))) => {
                        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
                        let mut frame = Vec::with_capacity(9 + bytes.len());
                        if encode_herdr_frame_into(&mut frame, channel, 2, &bytes).is_ok() {
                            let _ = out_tx.blocking_send(frame);
                        }
                        break;
                    }
                    Ok(Some(Event::Lost(_))) | Err(_) => break,
                    Ok(None) => {}
                }
            }
            attachment.abort();
        })
    };

    let mut to_pty = tokio::spawn(async move {
        loop {
            let (ch, kind, data) = match read_herdr_frame_async(&mut reader).await {
                Ok(frame) => frame,
                Err(e) => {
                    if let Some(io_err) = e.downcast_ref::<std::io::Error>()
                        && io_err.kind() == std::io::ErrorKind::UnexpectedEof
                    {
                        return Ok(());
                    }
                    return Err(e);
                }
            };
            if ch != channel {
                continue;
            }
            match kind {
                0 => {
                    if !data.is_empty()
                        && let Some((core, terminal)) = &target
                    {
                        canban_pty::activity::touch(core, terminal);
                    }
                    if write_tx.send(PtyWriteCmd::Input(data)).await.is_err() {
                        return Ok(());
                    }
                }
                6 => {
                    if write_tx.send(PtyWriteCmd::AutoInput(data)).await.is_err() {
                        return Ok(());
                    }
                }
                1 => {}
                2 => return Ok(()),
                3 if data.len() == 4 => {
                    let cols = u16::from_le_bytes(data[..2].try_into().unwrap());
                    let rows = u16::from_le_bytes(data[2..].try_into().unwrap());
                    if write_tx
                        .send(PtyWriteCmd::Resize(cols, rows))
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                4 if data.len() == 1 => {
                    if data[0] == 1
                        && let Some((core, terminal)) = &target
                    {
                        canban_pty::activity::touch(core, terminal);
                    }
                    if write_tx
                        .send(PtyWriteCmd::Focus(data[0] != 0))
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                5 => {
                    if let Ok(val) = serde_json::from_slice::<Value>(&data)
                        && let Some(facts) = parse_display_facts(&val)
                        && write_tx.send(PtyWriteCmd::Facts(facts)).await.is_err()
                    {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
    });

    let mut to_client = tokio::spawn(async move {
        let res: Result<()> = if want_zstd {
            use zstd::stream::raw::{Encoder, Operation, OutBuffer};
            let mut encoder = Encoder::new(1)?;
            let mut out_buf = vec![0u8; 64 * 1024];
            while let Some(chunk) = out_rx.recv().await {
                write_zstd_flushed(&mut encoder, &chunk, &mut out_buf, &mut writer).await?;
            }
            loop {
                let mut out = OutBuffer::around(&mut out_buf);
                let rem = encoder.finish(&mut out, true)?;
                if out.pos() > 0 {
                    writer.write_all(out.as_slice()).await?;
                }
                if rem == 0 {
                    break;
                }
            }
            writer.flush().await?;
            Ok(())
        } else {
            while let Some(chunk) = out_rx.recv().await {
                writer.write_all(&chunk).await?;
                writer.flush().await?;
            }
            Ok(())
        };
        let _ = writer.shutdown().await;
        res
    });

    let mut to_pty_done = false;
    let mut to_client_done = false;
    tokio::select! {
        biased;
        _ = stop_rx.changed() => {}
        _ = &mut to_pty => {
            to_pty_done = true;
            stop_flag.store(true, Ordering::SeqCst);
            let _ = reader_stop_tx.send(true);
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {}
                _ = tokio::time::timeout(Duration::from_millis(500), async {
                    let _ = (&mut to_client).await;
                    to_client_done = true;
                }) => {}
            }
        }
        _ = &mut to_client => {
            to_client_done = true;
        }
    }

    stop_flag.store(true, Ordering::SeqCst);
    let _ = reader_stop_tx.send(true);
    if !to_pty_done {
        to_pty.abort();
        let _ = to_pty.await;
    }
    if !to_client_done {
        to_client.abort();
        let _ = to_client.await;
    }
    let _ = pty_reader.await;
    // Do not block forever on a stalled child's master_writer during disconnect teardown.
    drop(pty_writer);
    Ok(())
}

async fn handle_pty_connect(
    server: Arc<AppServer>,
    read_half: tokio::io::ReadHalf<TransportStream>,
    mut writer: tokio::io::WriteHalf<TransportStream>,
    params: &Value,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let terminal = params["terminal"].as_str().map(str::to_owned);
    let expected_core_id = params["expected_core_id"].as_str().map(str::to_owned);
    let want_zstd = params["compression"].as_str() == Some("zstd-s2c");
    let attach_spec = params.get("attach").filter(|v| v.is_object()).cloned();
    let (target, _viewer) = if let Some(terminal) = terminal.as_ref() {
        let core_res = if server.inline_workers {
            server.verified_core_id()
        } else {
            let srv = server.clone();
            tokio::task::spawn_blocking(move || srv.verified_core_id()).await?
        };
        let core_id = match core_res {
            Ok(id) => {
                if let Some(expected) = expected_core_id
                    && id != expected
                {
                    let err = anyhow::anyhow!("Original core identity changed");
                    let _ = write_json_line_async(
                        &mut writer,
                        &json!({"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":format!("{err:#}")}}),
                    )
                    .await;
                    return Err(err);
                }
                id
            }
            Err(e) => {
                let _ = write_json_line_async(
                    &mut writer,
                    &json!({"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":format!("{e:#}")}}),
                )
                .await;
                return Err(e);
            }
        };
        let target = Some((core_id.clone(), terminal.clone()));
        let viewer = Some(canban_pty::activity::Viewer::new(&core_id, terminal));
        (target, viewer)
    } else {
        (None, None)
    };

    if *stop_rx.borrow() || server.stopped() {
        return Ok(());
    }

    let backend = server.pty_backend().clone();

    if let (Some(term), Some(spec)) = (terminal.as_deref(), attach_spec.as_ref()) {
        let cols = spec["cols"]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(80)
            .max(2);
        let rows = spec["rows"]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(24)
            .max(1);
        let display = parse_display_facts(&spec["display"]);
        let attach_res = if server.inline_workers {
            backend.attach(term, cols, rows, display.as_ref())
        } else {
            let term_owned = term.to_owned();
            let attach_backend = backend.clone();
            tokio::task::spawn_blocking(move || {
                attach_backend.attach(&term_owned, cols, rows, display.as_ref())
            })
            .await?
        };
        let attachment = match attach_res {
            Ok(att) => att,
            Err(e) => {
                let _ = write_json_line_async(
                    &mut writer,
                    &json!({"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":format!("{e:#}")}}),
                )
                .await;
                return Err(e);
            }
        };
        let mut reply_result = json!({
            "ready": true,
            "attached": true,
            "channel": 1,
            "automatic_input": attachment.automatic_input,
            "resized_on_attach": attachment.resized_on_attach,
        });
        if want_zstd {
            reply_result["compression"] = json!("zstd-s2c");
        }
        write_json_line_async(&mut writer, &json!({"result": reply_result})).await?;
        let reader = tokio::io::BufReader::new(read_half);
        let res = stream_pty_attachment(
            attachment,
            reader,
            writer,
            stop_rx,
            PtyStreamOptions {
                channel: 1,
                want_zstd,
                target,
                inline_workers: server.inline_workers,
            },
        )
        .await;
        drop(_viewer);
        return res;
    }

    write_json_line_async(&mut writer, &json!({"result": {"ready": true}})).await?;
    let mut reader = tokio::io::BufReader::new(read_half);
    let hello_line = tokio::select! {
        biased;
        _ = stop_rx.changed() => return Ok(()),
        line = canban_transport::read_bounded_line(&mut reader, canban_transport::MAX_FRAME_BYTES) => {
            match line? {
                Some(l) => l,
                None => return Ok(()),
            }
        }
    };
    let hello_req: Value = serde_json::from_str(&hello_line)?;
    let hello_id = hello_req.get("id").cloned().unwrap_or_else(|| json!(1));
    write_json_line_async(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": hello_id,
            "result": {
                "generation": 1,
                "framed": true,
                "methods": ["terminal.get", "terminal.attach"],
                "features": ["automatic_input"],
            }
        }),
    )
    .await?;

    let attachment = loop {
        let (ch, kind, data) = tokio::select! {
            biased;
            _ = stop_rx.changed() => return Ok(()),
            res = read_herdr_frame_async(&mut reader) => match res {
                Ok(f) => f,
                Err(e) => {
                    if let Some(io_err) = e.downcast_ref::<std::io::Error>()
                        && io_err.kind() == std::io::ErrorKind::UnexpectedEof
                    {
                        return Ok(());
                    }
                    return Err(e);
                }
            }
        };
        if ch != 0 || kind != 0 {
            continue;
        }
        let req: Value = serde_json::from_slice(&data)?;
        let req_id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req["method"].as_str().unwrap_or("");
        let req_params = req.get("params").cloned().unwrap_or_else(|| json!({}));
        if method == "terminal.attach" {
            let term_name = req_params["terminal"]
                .as_str()
                .or(terminal.as_deref())
                .unwrap_or("")
                .to_owned();
            let cols = req_params["cols"]
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(80)
                .max(2);
            let rows = req_params["rows"]
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(24)
                .max(1);
            let display = parse_display_facts(&req_params["display"]);
            let attach_res = if server.inline_workers {
                backend.attach(&term_name, cols, rows, display.as_ref())
            } else {
                let attach_backend = backend.clone();
                tokio::task::spawn_blocking(move || {
                    attach_backend.attach(&term_name, cols, rows, display.as_ref())
                })
                .await?
            };
            match attach_res {
                Ok(att) => {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "channel": 1,
                            "automatic_input": att.automatic_input,
                        }
                    });
                    let mut frame = Vec::new();
                    encode_herdr_frame_into(&mut frame, 0, 0, &serde_json::to_vec(&reply)?)?;
                    writer.write_all(&frame).await?;
                    writer.flush().await?;
                    break att;
                }
                Err(e) => {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": -32000, "message": format!("{e:#}")},
                    });
                    let mut frame = Vec::new();
                    encode_herdr_frame_into(&mut frame, 0, 0, &serde_json::to_vec(&reply)?)?;
                    writer.write_all(&frame).await?;
                    writer.flush().await?;
                    return Err(e);
                }
            }
        } else {
            let call_res = if server.inline_workers {
                backend.call(method, req_params)
            } else {
                let call_backend = backend.clone();
                let method_owned = method.to_owned();
                tokio::task::spawn_blocking(move || call_backend.call(&method_owned, req_params))
                    .await?
            };
            let reply = match call_res {
                Ok(res) => json!({"jsonrpc": "2.0", "id": req_id, "result": res}),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32000, "message": format!("{e:#}")},
                }),
            };
            let mut frame = Vec::new();
            encode_herdr_frame_into(&mut frame, 0, 0, &serde_json::to_vec(&reply)?)?;
            writer.write_all(&frame).await?;
            writer.flush().await?;
        }
    };

    let res = stream_pty_attachment(
        attachment,
        reader,
        writer,
        stop_rx,
        PtyStreamOptions {
            channel: 1,
            want_zstd: false,
            target,
            inline_workers: server.inline_workers,
        },
    )
    .await;
    drop(_viewer);
    res
}

#[cfg(test)]
async fn relay_input_async<R, W>(
    source: R,
    writer: &mut W,
    target: Option<(String, String)>,
    expect_hello: bool,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut reader = tokio::io::BufReader::new(source);
    if expect_hello {
        let mut hello = Vec::new();
        (&mut reader)
            .take(65536)
            .read_until(b'\n', &mut hello)
            .await?;
        ensure!(hello.last() == Some(&b'\n'), "Invalid viewer greeting");
        writer.write_all(&hello).await?;
        writer.flush().await?;
    }
    loop {
        let mut header = [0; 9];
        if let Err(e) = reader.read_exact(&mut header).await {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(());
            }
            return Err(e.into());
        }
        let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
        let length = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
        ensure!(length <= 16 * 1024 * 1024, "Invalid viewer frame size");
        let mut data = vec![0; length];
        reader.read_exact(&mut data).await?;
        if channel != 0
            && (header[4] == 0 && !data.is_empty() || header[4] == 4 && data == [1])
            && let Some((core, terminal)) = &target
        {
            canban_pty::activity::touch(core, terminal);
        }
        writer.write_all(&header).await?;
        writer.write_all(&data).await?;
        writer.flush().await?;
    }
}

impl AppServer {
    /// Evaluates overdue open `PendingAction` expirations via the scheduler's pure
    /// `Clock`-driven timer evaluator, marks expired actions `"expired"`, and advances
    /// any timed-out `waiting_bot_ask` `WorkflowRun` or cardless `ScheduledRun`.
    pub(super) fn pump_pending_action_timeouts(&self) -> Result<bool> {
        let now_ms = self.now_ms();
        let open_actions = self
            .store
            .lock()
            .unwrap()
            .db()
            .list_pending_actions(Some(PendingActionStatus::Open), 200)?;
        if open_actions.is_empty() {
            return Ok(false);
        }
        let snap = Snapshot {
            pending_actions: open_actions,
            ..Default::default()
        };
        let overdue = canban_scheduler::timers::evaluate_pending_action_timeouts_at(&snap, now_ms);
        if overdue.is_empty() {
            return Ok(false);
        }

        let config = self.config();
        let (expired_any, affected_cards, touched_schedules) =
            self.store.lock().unwrap().write(|db| {
                let mut expired_any = false;
                let mut affected_cards = Vec::new();
                let mut touched_schedules = false;
                for timeout in overdue {
                    if !db.expire_pending_action(&timeout.action_id, now_ms)? {
                        continue;
                    }
                    expired_any = true;
                    let Some(action) = db.get_pending_action(&timeout.action_id)? else {
                        continue;
                    };
                    if let Some(msg_id) = action.message_id.as_deref() {
                        super::workflow::mark_action_card_status(
                            db, msg_id, &action.id, "expired", now_ms,
                        )?;
                    }
                    if action.kind != "bot_ask" {
                        continue;
                    }
                    let wf_run_id = action
                        .resource_ref
                        .as_ref()
                        .filter(|r| r.kind == "workflow_run")
                        .map(|r| r.id.as_str())
                        .or_else(|| action.payload["workflow_run_id"].as_str());
                    if let Some(run_id) = wf_run_id {
                        if let Ok(mut run) = db.get::<WorkflowRun>(run_id)
                            && run.state == "waiting_bot_ask"
                        {
                            if let Some(card_id) = run.card_id.clone() {
                                if let Ok(mut card) = db.get::<Card>(&card_id) {
                                    let mut q = enqueue;
                                    canban_workflow_engine::runtime::timeout_bot_ask_card_at(
                                        db, &config, &mut card, &mut run, &mut q, now_ms,
                                    )?;
                                    affected_cards.push(card_id);
                                }
                            } else {
                                canban_workflow_engine::runtime::timeout_bot_ask_at(
                                    db, &mut run, now_ms,
                                )?;
                            }
                            super::workflow::materialize_workflow_run_bot_outputs(
                                db,
                                self.id_gen.as_ref(),
                                &mut run,
                                now_ms,
                            )?;
                        }
                        continue;
                    }
                    let sched_run_id = action
                        .resource_ref
                        .as_ref()
                        .filter(|r| r.kind == "scheduled_run")
                        .map(|r| r.id.as_str())
                        .or_else(|| action.payload["scheduled_run_id"].as_str());
                    if let Some(run_id) = sched_run_id
                        && super::schedules::timeout_scheduled_bot_ask_db(db, run_id, now_ms)?
                    {
                        touched_schedules = true;
                    }
                }
                Ok((expired_any, affected_cards, touched_schedules))
            })?;

        if expired_any {
            self.emit("actions", None);
            self.emit("chat", None);
            if touched_schedules {
                self.emit("schedules", None);
            }
            for card_id in affected_cards {
                self.emit("application", Some(card_id));
            }
        }
        Ok(expired_any)
    }

    pub(super) fn tick(&self) -> Result<()> {
        if canban_updater::handoff::active(&self.home) {
            return Ok(());
        }

        let events_changed = self.store.lock().unwrap().write(|db| {
            let before = db.conn.total_changes();
            events::pump_at_with_prune_state(
                db,
                &self.config(),
                self.now_ms(),
                Some(&self.last_cardless_prune_at),
            )?;
            Ok(db.conn.total_changes() != before)
        })?;
        let _ = self.pump_workflow_bot_outputs();
        let _ = self.pump_pending_action_timeouts();
        let _ = self.settle_idle_async_acp_messages();
        let _ = self.poll_active_swarm_observations();
        if events_changed || self.delivery_wake.lock().unwrap().is_none() {
            self.request_deliveries();
            self.request_scripts();
        }
        let _ = self.pump_workflow_agent_steps();
        let _ = self.pump_resolved_archives();
        self.observe_terminals()?;
        self.flush_agent_work()?;
        self.reconcile_merge_batches()?;
        self.pump_configuration()?;
        self.pump_schedules()?;
        self.pump_merge_batches()?;
        let reclaim_at = self.now_ms();
        self.presence.prune_expired(reclaim_at);
        let mut reclaim_snap = self
            .store
            .lock()
            .unwrap()
            .db()
            .runtime_snapshot()
            .unwrap_or_default();
        self.project_observation_freshness(&mut reclaim_snap);
        self.presence.retain_live(&reclaim_snap, reclaim_at);
        let reclaim_status = self.compute_reclaim_status(&reclaim_snap, reclaim_at);
        if self.presence.sync_emitted_reclaim(&reclaim_status) {
            self.emit("reclaim", None);
        }
        let _ = self.pump_admissions();
        let _ = self.pump_workflow_agent_steps();
        Ok(())
    }
    pub(super) fn list_herdr_terminals(
        &self,
        client: &canban_pty::Client,
        fresh: bool,
    ) -> Option<Vec<Value>> {
        let from_client = || {
            client
                .terminals()
                .ok()
                .and_then(|v| v["terminals"].as_array().cloned())
        };
        let from_inventory = || self.runtime_inventory().ok().map(|(_, records)| records);
        if fresh {
            from_client().or_else(from_inventory)
        } else {
            from_inventory().or_else(from_client)
        }
    }

    /// Finds a live (non-finished) Herdr terminal matching the workflow run/step/visit labels.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn find_live_labeled_terminal(
        &self,
        client: &canban_pty::Client,
        fresh: bool,
        run_label_key: &str,
        run_id: &str,
        step_label_key: &str,
        step_id: &str,
        visit_label_key: &str,
        visit: &str,
    ) -> Option<String> {
        let terminals = self.list_herdr_terminals(client, fresh)?;
        terminals.into_iter().find_map(|v| {
            let live = v["state"] != "finished";
            let matches_run = v["labels"][run_label_key].as_str() == Some(run_id);
            let matches_step = v["labels"][step_label_key].as_str() == Some(step_id);
            let matches_visit = v["labels"][visit_label_key]
                .as_str()
                .is_none_or(|vis| vis == visit);
            if live && matches_run && matches_step && matches_visit {
                v["address"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            } else {
                None
            }
        })
    }

    /// Best-effort kills an orphaned Herdr PTY and returns `true` only once the PTY is confirmed
    /// terminated, already finished/absent on a reachable core, or belonged to a superseded core.
    /// Returns `false` if Herdr is unreachable so callers can persist `orphan_kill_pending` and
    /// retry cleanup on the next tick without launching duplicates.
    pub(super) fn confirm_orphan_terminal_terminated(
        &self,
        client: &canban_pty::Client,
        addr: &str,
        expected_core: Option<&str>,
    ) -> bool {
        if addr.is_empty() {
            return true;
        }
        if let Some(cid) = expected_core
            && let Ok(actual_core) = self.verified_core_id()
            && actual_core != cid
        {
            return true;
        }
        if client
            .call("terminal.kill", json!({ "terminal": addr }))
            .is_ok()
        {
            return true;
        }
        if let Ok(v) = client.get(addr) {
            return v["state"] == "finished";
        }
        if let Ok(list) = client.terminals()
            && let Some(arr) = list["terminals"].as_array()
        {
            return !arr
                .iter()
                .any(|v| v["address"].as_str() == Some(addr) && v["state"] != "finished");
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_tcp_streams_are_removed_immediately_after_client_disconnect_or_auth_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let app = AppServer::open(home.clone(), PathBuf::from("/bin/echo")).unwrap();
        app.config.write().unwrap().hc = "/usr/bin/false".into();
        let running = app
            .start_with_listen(Some(ServerListenConfig {
                tailscale: false,
                port: 0,
                listen: Some("127.0.0.1:0".into()),
                trust_tailscale_self: true,
            }))
            .unwrap();
        let addr = app.bound_tcp_addrs().into_iter().next().unwrap();
        let server_pk = app.server_pubkey();
        let client_kp = Arc::new(canban_transport::NoiseKeypair::generate().unwrap());
        let unauth_kp = Arc::new(canban_transport::NoiseKeypair::generate().unwrap());
        app.authorize_device_pubkey("runtime-test", &client_kp.public_b64())
            .unwrap();

        // 1. Open an idle authenticated Noise_XX + yamux/1 session and verify it is tracked while open.
        let live_client = canban_transport::ClientTransport::connect_tcp(
            addr.clone(),
            Some(server_pk.clone()),
            canban_transport::TcpAuthMode::Key,
            "runtime-test".into(),
            client_kp.clone(),
        )
        .unwrap();
        let ping_live = live_client.call("app.ping", &json!({})).unwrap();
        assert_eq!(ping_live["server_id"], app.server_id());
        assert_eq!(app.active_tcp_count(), 1);

        // Close the live client and wait for the handler task to observe EOF.
        drop(live_client);
        let wait_empty = || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                if app.active_tcp_count() == 0 {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        };
        assert!(
            wait_empty(),
            "active_tcp_connections leaked after client closed TCP socket"
        );

        // 2. Churn reachability probes, unauthorized key rejections, legacy plaintext rejections,
        //    and one-shot encrypted RPCs, verifying zero descriptors remain tracked.
        for _ in 0..10 {
            network::probe_tcp_reachable(&addr, Duration::from_secs(3)).unwrap();

            let unauth_probe = client::rpc_tcp(
                &addr,
                Some(&server_pk),
                canban_transport::TcpAuthMode::Key,
                unauth_kp.clone(),
                "host.probe",
                json!({}),
            )
            .unwrap_err();
            assert!(
                format!("{unauth_probe:#}").contains("auth_failed:"),
                "unauthorized client key must be rejected: {unauth_probe:#}"
            );

            let ping = client::rpc_tcp(
                &addr,
                Some(&server_pk),
                canban_transport::TcpAuthMode::Key,
                client_kp.clone(),
                "app.ping",
                json!({}),
            )
            .unwrap();
            assert_eq!(ping["server_id"], app.server_id());
        }
        assert!(
            wait_empty(),
            "active_tcp_connections accumulated leaked descriptors across short-lived TCP RPCs"
        );

        // 3. Verify shutdown still unblocks an actively open idle Noise_XX + yamux connection cleanly.
        let held = canban_transport::ClientTransport::connect_tcp(
            addr.clone(),
            Some(server_pk),
            canban_transport::TcpAuthMode::Key,
            "runtime-held".into(),
            client_kp,
        )
        .unwrap();
        let ping_held = held.call("app.ping", &json!({})).unwrap();
        assert!(ping_held["api_version"].as_u64().is_some());
        assert!(app.active_tcp_count() > 0);

        drop(running);
        assert!(wait_empty());
        drop(held);
    }

    fn encode_relay_frame(out: &mut Vec<u8>, channel: u32, kind: u8, payload: &[u8]) {
        out.extend_from_slice(&channel.to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
    }

    #[test]
    fn async_relay_input_touches_activity_only_on_human_input() {
        let core = format!("async-relay-core-{}", uuid_session_id());
        let terminal = "term-1".to_owned();
        let _lease = canban_pty::activity::Viewer::new(&core, &terminal);
        let before = canban_pty::activity::get(&core, &terminal).last_at;
        std::thread::sleep(Duration::from_millis(5));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut non_human = b"{\"method\":\"viewer\"}\n".to_vec();
        // Control/render ack (kind=1) and channel 0 traffic must not touch activity.
        encode_relay_frame(&mut non_human, 7, 1, &[0, 0, 0, 0]);
        encode_relay_frame(&mut non_human, 0, 0, b"ignore-channel-0");
        let mut forwarded_non_human = Vec::new();
        rt.block_on(relay_input_async(
            non_human.as_slice(),
            &mut forwarded_non_human,
            Some((core.clone(), terminal.clone())),
            true,
        ))
        .unwrap();
        assert_eq!(forwarded_non_human, non_human);
        assert_eq!(canban_pty::activity::get(&core, &terminal).last_at, before);

        let mut human = b"{\"method\":\"viewer\"}\n".to_vec();
        encode_relay_frame(&mut human, 7, 0, b"human input");
        let mut forwarded_human = Vec::new();
        rt.block_on(relay_input_async(
            human.as_slice(),
            &mut forwarded_human,
            Some((core.clone(), terminal.clone())),
            true,
        ))
        .unwrap();
        assert_eq!(forwarded_human, human);
        assert!(canban_pty::activity::get(&core, &terminal).last_at > before);
    }

    #[cfg(unix)]
    #[test]
    fn async_pty_connect_relay_forwards_bytes_and_cleans_up_viewer_and_tcp_count() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");

        let app = AppServer::open(home.clone(), PathBuf::from("/bin/echo")).unwrap();
        let running = app
            .start_with_listen(Some(ServerListenConfig {
                tailscale: false,
                port: 0,
                listen: Some("127.0.0.1:0".into()),
                trust_tailscale_self: true,
            }))
            .unwrap();
        let core_id = app.herdr_client().status().unwrap()["core"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let launched = app
            .herdr_client()
            .launch(
                vec!["/bin/cat".into()],
                dir.path().to_str().unwrap(),
                Default::default(),
                Default::default(),
            )
            .unwrap();
        let term_id = launched["terminal"].as_str().unwrap().to_owned();

        let addr = app.bound_tcp_addrs().into_iter().next().unwrap();
        let server_pk = app.server_pubkey();
        let client_kp = Arc::new(canban_transport::NoiseKeypair::generate().unwrap());
        app.authorize_device_pubkey("runtime-test", &client_kp.public_b64())
            .unwrap();

        let transport = canban_transport::ClientTransport::connect_tcp(
            addr,
            Some(server_pk),
            canban_transport::TcpAuthMode::Key,
            "runtime-relay".into(),
            client_kp,
        )
        .unwrap();
        let stream = transport
            .open_sync_stream(Some(Duration::from_secs(5)), Some(Duration::from_secs(5)))
            .unwrap();
        let (read_io, mut write_io) = (stream.reader, stream.writer);
        canban_transport::write_json_line(
            &mut write_io,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "pty.connect",
                "params": {
                    "terminal": term_id,
                    "attach": {"cols": 80, "rows": 24},
                },
            }),
        )
        .unwrap();

        let mut reader = BufReader::new(read_io);
        let mut ready_line = String::new();
        reader.read_line(&mut ready_line).unwrap();
        let ready_json: Value = serde_json::from_str(&ready_line).unwrap();
        assert_eq!(ready_json["result"]["ready"], true);
        assert_eq!(ready_json["result"]["attached"], true);
        let channel = ready_json["result"]["channel"].as_u64().unwrap() as u32;

        let before_activity = canban_pty::activity::get(&core_id, &term_id);
        assert_eq!(before_activity.viewers, 1);
        assert_eq!(app.active_tcp_count(), 1);

        std::thread::sleep(Duration::from_millis(5));
        let mut relay_payload = Vec::new();
        encode_relay_frame(&mut relay_payload, channel, 0, b"hello relay\n");
        write_io.write_all(&relay_payload).unwrap();
        write_io.flush().unwrap();

        let mut collected = Vec::new();
        let dl = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < dl {
            let mut hdr = [0u8; 9];
            std::io::Read::read_exact(&mut reader, &mut hdr).unwrap();
            let ch = u32::from_le_bytes(hdr[..4].try_into().unwrap());
            let kind = hdr[4];
            let len = u32::from_le_bytes(hdr[5..].try_into().unwrap()) as usize;
            let mut body = vec![0u8; len];
            if len > 0 {
                std::io::Read::read_exact(&mut reader, &mut body).unwrap();
            }
            if ch == channel && kind == 0 {
                collected.extend_from_slice(&body);
                if String::from_utf8_lossy(&collected).contains("hello relay") {
                    break;
                }
            }
        }
        assert!(
            String::from_utf8_lossy(&collected).contains("hello relay"),
            "expected echoed PTY bytes, got {:?}",
            String::from_utf8_lossy(&collected)
        );
        assert!(canban_pty::activity::get(&core_id, &term_id).last_at > before_activity.last_at);

        drop(reader);
        drop(write_io);
        drop(transport);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if canban_pty::activity::get(&core_id, &term_id).viewers == 0
                && app.active_tcp_count() == 0
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(canban_pty::activity::get(&core_id, &term_id).viewers, 0);
        assert_eq!(app.active_tcp_count(), 0);
        let _ = app
            .herdr_client()
            .call("terminal.kill", json!({"terminal": term_id}));
        drop(running);
    }
}
