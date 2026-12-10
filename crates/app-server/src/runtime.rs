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

impl AppServer {
    pub fn start(self: &Arc<Self>) -> Result<Running> {
        self.start_with_listen(None)
    }

    fn run_startup_recovery(&self) -> Result<()> {
        // Verify retained statuses again after restart; never reclaim immediately from old idle time.
        self.store.lock().unwrap().write(|db| {
            for mut item in db.list::<TerminalEntry>()? {
                let mut changed = false;
                if let Some(a) = &mut item.agent
                    && !a.finished()
                    && a.terminal.is_some()
                {
                    if matches!(a.close_state.as_str(), "waiting" | "pending" | "manual") {
                        a.close_state.clear();
                        a.turn_ended_at = None;
                    }
                    a.connection_state = "checking".into();
                    a.lifecycle.observed_at = None;
                    a.lifecycle.idle_since = None;
                    changed = true;
                }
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
                    changed = true;
                }
                if changed {
                    db.save(&item)?;
                }
            }
            Ok(())
        })?;
        // Persisted starting intents must not be replayed as fresh launches.
        // A known binding can reconnect. A lost launch reply remains unknown.
        self.store.lock().unwrap().write(|db| {
            for mut item in db.list::<TerminalEntry>()? {
                let Some(run) = &mut item.agent else {
                    continue;
                };
                if run.state != "starting" {
                    continue;
                }
                run.state = if run.terminal.is_some() {
                    "running"
                } else {
                    "unknown"
                }
                .into();
                let is_unknown = run.state == "unknown";
                let card_id = run.card_id.clone();
                db.save(&item)?;
                if is_unknown {
                    let mut card: Card = db.get(&card_id)?;
                    attention(
                        db,
                        &mut card,
                        "Launch interrupted before its receipt was saved. Inspect Herdr before explicitly retrying.",
                        self.now_ms(),
                    )?;
                    if let Some(gate) = &mut card.human_gate
                        && gate.terminal_id.is_none()
                    {
                        gate.terminal_id = Some(item.id.clone());
                    }
                    card.revision += 1;
                    db.save(&card)?;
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
        self.migrate_exit_failures()?;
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
    /// socket dispatcher: request/response RPCs, `app.subscribe`, and `herdr.connect`) over any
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
        self.migrate_exit_failures()?;
        self.start_runtime();
        self.start_github_workers();
        self.start_update_checks();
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

        if method == "herdr.connect" {
            if !first {
                let err_reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"herdr.connect must be the first frame on a relay socket"}});
                let _ = write_json_line_async(&mut writer, &err_reply).await;
                return Ok(());
            }
            if has_pipelined {
                let err_reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"Unexpected bytes pipelined after herdr.connect"}});
                let _ = write_json_line_async(&mut writer, &err_reply).await;
                return Ok(());
            }
            let params = input["params"].clone();
            return handle_herdr_connect(server, reader.into_inner(), writer, &params, stop_rx)
                .await;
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
        let call_res = server
            .run_work(move || srv.call_inner(&method, params, true))
            .await?;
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

async fn stream_pty_attachment(
    attachment: canban_pty::stream::Attachment,
    channel: u32,
    mut reader: tokio::io::BufReader<tokio::io::ReadHalf<TransportStream>>,
    mut writer: tokio::io::WriteHalf<TransportStream>,
    want_zstd: bool,
    target: Option<(String, String)>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let input_writer = attachment.input_writer();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop_flag);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (write_tx, mut write_rx) = tokio::sync::mpsc::channel::<PtyWriteCmd>(64);

    let pty_writer = tokio::task::spawn_blocking(move || {
        while let Some(cmd) = write_rx.blocking_recv() {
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
    });

    let pty_reader = tokio::task::spawn_blocking(move || {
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
    });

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

async fn handle_herdr_connect(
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
        let srv = server.clone();
        let core_res = tokio::task::spawn_blocking(move || srv.verified_core_id()).await?;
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
        let term_owned = term.to_owned();
        let attach_backend = backend.clone();
        let attach_res = tokio::task::spawn_blocking(move || {
            attach_backend.attach(&term_owned, cols, rows, display.as_ref())
        })
        .await?;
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
        let res =
            stream_pty_attachment(attachment, 1, reader, writer, want_zstd, target, stop_rx).await;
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
            let attach_backend = backend.clone();
            let attach_res = tokio::task::spawn_blocking(move || {
                attach_backend.attach(&term_name, cols, rows, display.as_ref())
            })
            .await?;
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
            let call_backend = backend.clone();
            let method_owned = method.to_owned();
            let call_res =
                tokio::task::spawn_blocking(move || call_backend.call(&method_owned, req_params))
                    .await?;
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

    let res = stream_pty_attachment(attachment, 1, reader, writer, false, target, stop_rx).await;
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
        if events_changed || self.delivery_wake.lock().unwrap().is_none() {
            self.request_deliveries();
            self.request_scripts();
        }
        let _ = self.pump_cardless_agents();
        let _ = self.pump_resolved_archives();
        self.observe_terminals()?;
        self.flush_agent_work()?;
        self.reconcile_merge_batches()?;
        self.pump_configuration()?;
        self.pump_schedules()?;
        self.pump_merge_batches()?;
        let client = self.herdr_client();
        let bound: Vec<_> = self
            .store
            .lock()
            .unwrap()
            .db()
            .list::<TerminalEntry>()?
            .into_iter()
            .filter(|t| {
                t.agent.as_ref().is_some_and(|a| {
                    a.terminal.is_some()
                        && (!a.finished()
                            || a.observed
                                .as_ref()
                                .is_some_and(|v| v["state"] == "finished")
                                && a.output_path.is_none())
                })
            })
            .collect();
        if !bound.is_empty() {
            let (core_id, values) = match self.runtime_inventory() {
                Ok(value) => value,
                Err(e) => {
                    for entry in &bound {
                        self.connection_lost(
                            entry,
                            "unavailable",
                            &format!("Herdr unavailable: {e:#}"),
                        )?;
                    }
                    (String::new(), Vec::new())
                }
            };
            for entry in bound {
                if core_id.is_empty() {
                    continue;
                }
                let run = entry.agent.as_ref().unwrap();
                if run.core_id.as_deref() != Some(core_id.as_str()) {
                    self.connection_lost(&entry,"replaced","Original Herdr core identity changed; inspect the original runtime before starting a replacement")?;
                    continue;
                }
                let Some(value) = values
                    .iter()
                    .find(|v| v["address"].as_str() == run.terminal.as_deref())
                else {
                    self.runtime_missing(&entry)?;
                    continue;
                };
                let finished = value["state"] == "finished";
                if finished && run.output_path.is_none() {
                    let _ = self.capture_output(&entry);
                }
                let observed = canban_pty::observation(value);
                self.observe_lifecycle(&entry, &observed)?;
                if run.observed.as_ref() != Some(&observed)
                    || run.connection_state != "connected"
                    || (finished && run.close_state != "closed")
                {
                    let card_id = run.card_id.clone();
                    let run_terminal = run.terminal.clone();
                    let run_number = run.number;
                    self.store.lock().unwrap().write(|db| {
                        let now_ms = self.now_ms();
                        let mut current_entry: TerminalEntry = db.get(&entry.id)?;
                        let Some(current) = &mut current_entry.agent else {
                            return Ok(());
                        };
                        current.observed = Some(observed.clone());
                        if matches!(
                            current.connection_state.as_str(),
                            "unavailable" | "replaced"
                        ) {
                            log(
                                db,
                                &db.get::<Card>(&card_id)?,
                                "execution.reconnected",
                                "system",
                                "Reconnected to the original terminal",
                                Some(entry.id.clone()),
                                json!({"terminal":run_terminal}),
                                now_ms,
                            )?;
                        }
                        current.connection_state = "connected".into();
                        if finished {
                            current.close_state = "closed".into();
                            if current.lifecycle.close_reason == "idle" {
                                current.state = "idle_closed".into();
                                let closed_msg = if current.provider_session_id.is_some() {
                                    "Idle Agent exited; exact conversation retained for resume"
                                } else {
                                    "Idle Agent terminal closed; Card history retained"
                                };
                                log(
                                    db,
                                    &db.get::<Card>(&card_id)?,
                                    "execution.idle_closed",
                                    "system",
                                    closed_msg,
                                    Some(entry.id.clone()),
                                    json!({"run_number":run_number}),
                                    now_ms,
                                )?;
                            } else if matches!(
                                current.state.as_str(),
                                "running" | "working" | "starting" | "needs_report"
                            ) {
                                let card = db.get::<Card>(&card_id)?;
                                if card.resolved() {
                                    current.state = "completed".into();
                                    current.completed_at = Some(now_ms);
                                    current.close_state = String::new();
                                } else {
                                    current.state = "failed".into();
                                    current.error =
                                        Some("Agent exited without reporting an outcome".into());
                                    log(
                                        db,
                                        &card,
                                        "execution.failed",
                                        "system",
                                        current.error.as_deref().unwrap(),
                                        Some(entry.id.clone()),
                                        json!({"run_number":run_number,"exit_code":observed["exit_code"]}),
                                        now_ms,
                                    )?;
                                }
                            }
                        }
                        db.save(&current_entry)
                    })?;
                    let agent_stopped = finished
                        || matches!(
                            observed["status"]["state"].as_str(),
                            Some("idle" | "done" | "blocked" | "error")
                        )
                        || observed["status"]["state"].is_null();
                    if agent_stopped {
                        self.request_deliveries();
                        self.request_scripts();
                    }
                    if finished {
                        self.terminal_contexts
                            .lock()
                            .unwrap()
                            .retain(|c| c.terminal_id != entry.id);
                        let _ = self.try_auto_archive_resolved(&card_id);
                    }
                    self.emit("runtime", Some(card_id));
                }
            }
        }
        let timed_out_closing: Vec<TerminalEntry> = self
            .store
            .lock()
            .unwrap()
            .db()
            .list::<TerminalEntry>()?
            .into_iter()
            .filter(|t| {
                t.agent.as_ref().is_some_and(|a| {
                    a.close_state == "closing"
                        && a.close_requested_at
                            .is_some_and(|ts| self.now_ms().saturating_sub(ts) > 30_000)
                })
            })
            .collect();
        for entry in timed_out_closing {
            let run = entry.agent.as_ref().unwrap();
            if run.lifecycle.close_reason == "idle" {
                let fallback = (|| -> Result<bool> {
                    let Some(terminal) = run.terminal.as_deref() else {
                        return Ok(false);
                    };
                    if self.verified_core_id().ok().as_deref() != run.core_id.as_deref() {
                        return Ok(false);
                    }
                    let actual = client.get(terminal)?;
                    if actual["state"] == "finished" {
                        return Ok(true);
                    }
                    if actual["state"] != "live"
                        || !matches!(actual["status"]["state"].as_str(), Some("idle" | "done"))
                    {
                        return Ok(false);
                    }
                    let _ = self.capture_output(&entry);
                    client.call("terminal.kill", json!({"terminal": terminal}))?;
                    Ok(true)
                })();
                match fallback {
                    Ok(true) => {
                        self.store.lock().unwrap().write(|db| {
                            let mut current_entry: TerminalEntry = db.get(&entry.id)?;
                            if let Some(current) = &mut current_entry.agent
                                && current.close_state == "closing"
                            {
                                current.close_requested_at = Some(self.now_ms());
                                db.save(&current_entry)?;
                            }
                            Ok(())
                        })?;
                        continue;
                    }
                    Ok(false) => {
                        // Agent resumed working or Core changed while closing; cancel the idle close cleanly.
                        self.store.lock().unwrap().write(|db| {
                            let mut current_entry: TerminalEntry = db.get(&entry.id)?;
                            if let Some(current) = &mut current_entry.agent
                                && current.close_state == "closing"
                            {
                                current.close_state.clear();
                                current.close_requested_at = None;
                                current.lifecycle.close_reason.clear();
                                db.save(&current_entry)?;
                            }
                            Ok(())
                        })?;
                        continue;
                    }
                    Err(_) => {}
                }
            }
            self.store.lock().unwrap().write(|db| {
                let mut current_entry: TerminalEntry = db.get(&entry.id)?;
                let Some(current) = &mut current_entry.agent else {
                    return Ok(());
                };
                if current.close_state != "closing" {
                    return Ok(());
                }
                current.close_state = "error".into();
                current.error = Some(
                    "Agent did not exit after the normal exit request. Inspect its terminal or use End session."
                        .into(),
                );
                let err_msg = current.error.clone().unwrap();
                let card_id = current.card_id.clone();
                let close_reason = current.lifecycle.close_reason.clone();
                let run_num = current.number;
                let mut card: Card = db.get(&card_id)?;
                let now_ms = self.now_ms();
                if close_reason == "idle" {
                    db.save(&canban_notifications::attention_at(
                        &card.project_id,
                        &card.id,
                        &err_msg,
                        now_ms,
                    ))?;
                    log(
                        db,
                        &card,
                        "execution.idle_close_failed",
                        "system",
                        &err_msg,
                        Some(entry.id.clone()),
                        json!({"run_number":run_num}),
                        now_ms,
                    )?;
                } else {
                    attention(db, &mut card, &err_msg, now_ms)?;
                    card.revision += 1;
                    db.save(&card)?;
                }
                db.save(&current_entry)
            })?;
        }
        self.deliver_questions(&client)?;
        self.close_idle(&client)?;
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
        let snapshot = self.snapshot()?;
        if self.observer_running.load(Ordering::SeqCst) && self.runtime_inventory().is_err() {
            return Ok(());
        }
        let next_entry =
            canban_scheduler::next_at(&snapshot, self.config().scheduler.max_agents, self.now_ms());
        if let Some(next_entry) = next_entry {
            let admitted = self.store.lock().unwrap().write(|db| {
                let now_ms = self.now_ms();
                let mut entry: TerminalEntry = db.get(&next_entry.id)?;
                let current = db.snapshot()?;
                if canban_scheduler::active_count_at(&current, now_ms)
                    >= self.config().scheduler.max_agents
                    || !canban_scheduler::eligible_at(&current, &entry, now_ms)
                {
                    return Ok(None);
                }
                let env_matches = entry.agent.as_ref().is_some_and(|a| {
                    a.applied_env_fingerprint.is_empty()
                        || self
                            .expected_agent_env_fingerprint_with_db(db, &current, &entry)
                            .as_deref()
                            == Some(a.applied_env_fingerprint.as_str())
                });
                let continue_in_place = env_matches
                    && canban_scheduler::can_continue_in_place_at(&current, &entry, now_ms);
                let Some(agent) = &mut entry.agent else {
                    return Ok(None);
                };
                let card: Card = db.get(&agent.card_id)?;
                if !card.active() {
                    if agent.state == "queued" {
                        agent.state = "cancelled".into();
                    }
                    agent.pending = None;
                    db.save(&entry)?;
                    return Ok(None);
                }
                if continue_in_place {
                    return Ok(Some((entry, true, None)));
                }
                let stale_terminal = (!agent.finished())
                    .then(|| {
                        agent
                            .terminal
                            .clone()
                            .map(|addr| (addr, agent.core_id.clone()))
                    })
                    .flatten();
                if agent.pending.is_some() {
                    let number = u32::try_from(db.counter(&format!("card-attempt:{}", card.id))?)?;
                    let had_session = agent.provider_session_id.is_some();
                    agent.promote_pending_at(now_ms);
                    agent.card_number = card.number;
                    agent.number = number;
                    agent.resume_session = had_session && !agent.trigger.is_automatic();
                    if !agent.resume_session {
                        agent.workspace = None;
                        agent.cwd.clear();
                        agent.provider_session_id = None;
                    }
                    agent.terminal = None;
                    agent.core_id = None;
                    agent.observed = None;
                    agent.output_path = None;
                    agent.response_path = None;
                    agent.close_state.clear();
                    agent.connection_state.clear();
                }
                let project: Project = db.get(&agent.project_id)?;
                agent.directory = Some(if agent.resume_session {
                    agent
                        .directory
                        .clone()
                        .or_else(|| agent.workspace.as_ref().map(|w| w.directory.clone()))
                        .or_else(|| card.workspace.as_ref().map(|w| w.directory.clone()))
                        .unwrap_or_else(|| project.directory.clone())
                } else {
                    project.directory.clone()
                });
                if agent.started_at.is_none() {
                    agent.started_at = Some(now_ms);
                }
                agent.state = "starting".into();
                db.save(&entry)?;
                Ok(Some((entry, false, stale_terminal)))
            })?;
            if let Some((entry, continue_in_place, stale_terminal)) = admitted {
                let res = if continue_in_place {
                    self.continue_assignment(&entry, &snapshot)
                } else {
                    if let Some((addr, expected_core)) = stale_terminal
                        && expected_core.as_deref().is_none_or(|cid| {
                            client
                                .status()
                                .ok()
                                .and_then(|s| s["core"]["id"].as_str().map(str::to_owned))
                                .as_deref()
                                == Some(cid)
                        })
                    {
                        let _ = client.call("terminal.kill", json!({ "terminal": addr }));
                    }
                    self.launch(&entry, &snapshot)
                };
                if let Err(e) = res
                    && !continue_in_place
                {
                    let receipt_uncertain =
                        e.downcast_ref::<crate::LaunchReceiptUncertain>().is_some();
                    self.launch_failed(&entry, &format!("{e:#}"), receipt_uncertain)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn connection_lost(
        &self,
        entry: &TerminalEntry,
        state: &str,
        message: &str,
    ) -> Result<()> {
        let Some(run) = &entry.agent else {
            return Ok(());
        };
        if run.connection_state == state {
            return Ok(());
        }
        let card_id = run.card_id.clone();
        let terminal = run.terminal.clone();
        self.store.lock().unwrap().write(|db| {
            let mut current_entry: TerminalEntry = db.get(&entry.id)?;
            let Some(current) = &mut current_entry.agent else {
                return Ok(());
            };
            if current.connection_state == state {
                return Ok(());
            }
            current.connection_state = state.into();
            db.save(&current_entry)?;
            let card: Card = db.get(&card_id)?;
            log(
                db,
                &card,
                "execution.disconnected",
                "system",
                message,
                Some(entry.id.clone()),
                json!({"terminal":terminal,"connection_state":state}),
                self.now_ms(),
            )
        })?;
        self.emit("runtime", Some(card_id));
        Ok(())
    }
    pub(super) fn deliver_questions(&self, client: &canban_pty::Client) -> Result<()> {
        let snapshot = self.snapshot()?;
        for question in snapshot
            .questions
            .iter()
            .filter(|q| matches!(q.state.as_str(), "pending" | "delivered"))
        {
            let target_entry = question
                .terminal_id
                .as_ref()
                .and_then(|tid| snapshot.terminals.iter().find(|t| &t.id == tid))
                .or_else(|| {
                    snapshot.terminals.iter().rev().find(|t| {
                        t.agent.as_ref().is_some_and(|a| {
                            a.card_id == question.card_id && a.profile.id == question.profile_id
                        })
                    })
                });
            let Some(entry) = target_entry else {
                continue;
            };
            let Some(att) = entry.agent.as_ref() else {
                continue;
            };
            if matches!(att.state.as_str(), "completed" | "backlog" | "idle_closed")
                && !(att.terminal.is_some() && !att.finished())
                && att.pending.is_none()
                && question.state == "pending"
            {
                // A question that raced task completion follows the same conversation
                // after close. It is never silently redirected to the Reviewer.
                let config = self.config();
                self.store.lock().unwrap().write(|db| {
                    let mut q: Question = db.get(&question.id)?;
                    if q.state == "replied" {
                        return Ok(());
                    }
                    let mut card: Card = db.get(&q.card_id)?;
                    if !card.active() {
                        return Ok(());
                    }
                    let project: Project = db.get(&card.project_id)?;
                    let stage = canban_workflow_engine::stage(&project.workflow, &card.stage)?;
                    let is_card_created = db
                        .get::<Event>(&q.comment_id)
                        .ok()
                        .is_some_and(|e| e.kind == "card.created");
                    let instruction = crate::sessions::render_card_mention_instruction(
                        &q.profile_id,
                        if is_card_created { None } else { Some(&q.body) },
                    );
                    let follow_up = enqueue(
                        db,
                        &config,
                        &mut card,
                        &project,
                        stage,
                        ExecutionTrigger::Comment {
                            comment_id: q.comment_id.clone(),
                        },
                        Some(&q.profile_id),
                        Some(instruction),
                        self.now_ms(),
                    )?
                    .context("Could not retain question")?;
                    q.terminal_id = Some(follow_up.id);
                    q.state = "pending".into();
                    db.save(&q)
                })?;
                continue;
            }
            if question.state != "pending"
                || !matches!(
                    att.state.as_str(),
                    "running" | "working" | "blocked" | "completed"
                )
            {
                continue;
            }
            let Some(terminal) = &att.terminal else {
                continue;
            };
            if att
                .observed
                .as_ref()
                .is_some_and(|v| v["state"] == "finished")
            {
                continue;
            }
            if att.runtime_status_at(self.now_ms()) == "blocked"
                || att.connection_state != "connected"
            {
                continue;
            }
            let Some(card) = snapshot.cards.iter().find(|c| c.id == question.card_id) else {
                continue;
            };
            self.store.lock().unwrap().write(|db| {
                let mut q: Question = db.get(&question.id)?;
                q.state = "delivering".into();
                q.terminal_id = Some(entry.id.clone());
                db.save(&q)
            })?;
            let qid_quoted = canban_context::shell_quote(&question.id);
            let proj_quoted = canban_context::shell_quote(&card.project_id);
            let card_number = card.number.to_string();
            let text = canban_context::render_template(
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../prompts/runtime/live_question_delivery.txt"
                ))
                .trim_end(),
                &[
                    ("question_id", &question.id),
                    ("question_body", &question.body),
                    ("question_id_quoted", &qid_quoted),
                    ("project_id", &proj_quoted),
                    ("card_number", &card_number),
                ],
            );
            let result = (|| -> Result<Value> {
                ensure!(
                    Some(self.verified_core_id()?) == att.core_id,
                    "Original core identity changed"
                );
                let sent =
                    client.call("terminal.send", json!({"terminal":terminal,"text":text}))?;
                self.check_failpoint(canban_types::FP_HERDR_AFTER_SEND_BEFORE_DB)?;
                Ok(sent)
            })();
            self.store.lock().unwrap().write(|db|{
                let mut q:Question=db.get(&question.id)?;
                if q.state=="replied"{return Ok(());}
                match &result {Ok(_)=>q.state="delivered".into(),Err(e)=>{q.state="delivery_unknown".into();q.error=Some(format!("{e:#}"));let mut c:Card=db.get(&q.card_id)?;attention(db,&mut c,"Question delivery needs inspection; open the Agent terminal. It was not automatically resent.",self.now_ms())?;c.revision+=1;db.save(&c)?;}}
                db.save(&q)
            })?;
            self.emit("question", Some(question.card_id.clone()));
        }
        Ok(())
    }
    pub(super) fn launch(&self, entry: &TerminalEntry, snapshot: &Snapshot) -> Result<()> {
        let _gate = self.terminal_gate.lock().unwrap();
        let att = entry
            .agent
            .as_ref()
            .context("Terminal has no Agent execution to launch")?;
        ensure!(
            self.store
                .lock()
                .unwrap()
                .db()
                .get::<Card>(&att.card_id)?
                .active(),
            "Card was archived before launch"
        );
        let project = snapshot
            .projects
            .iter()
            .find(|p| p.id == att.project_id)
            .context("Project missing")?;
        let card = snapshot
            .cards
            .iter()
            .find(|c| c.id == att.card_id)
            .context("Card missing")?;
        let directory = att
            .directory
            .clone()
            .context("Execution directory was not admitted")?;
        let ops = self.ops();
        let resuming = att.resume_session;
        let mut project = project.clone();
        let wf_run = if let Some(id) = &att.workflow_run_id {
            let wf = self.store.lock().unwrap().db().get::<WorkflowRun>(id)?;
            project.workflow.workspace = wf.definition.workspace.clone();
            Some(wf)
        } else {
            None
        };
        project.directory = directory.clone();
        let mut prepared = card.clone();
        if resuming && !att.cwd.is_empty() {
            prepared.worktree = Some(att.cwd.clone());
            if let Some(w) = &att.workspace {
                prepared.branch = w.branch.clone();
                prepared.base_commit = w.base_commit.clone();
                project.target_branch = w.target_branch.clone();
            }
        } else if prepared
            .workspace
            .as_ref()
            .is_some_and(|w| w.directory != directory)
        {
            ensure!(
                card.delivery.is_some(),
                "This Card has undelivered work in its previous directory. Accept/hand off that work before starting a stage in the new directory; Resume still uses the original workspace."
            );
            prepared.worktree = None;
            prepared.branch = None;
            prepared.base_commit = None;
        }
        let mut pr_tracking = None;
        let cwd = if resuming && !att.cwd.is_empty() {
            ops.resume(&self.home, &project, &prepared)?
        } else {
            pr_tracking = self.prepare_pr_card_source(&prepared, &mut project, &ops)?;
            ops.prepare(&self.home, &project, &prepared)?
        };
        let cwd_str = cwd.to_string_lossy().into_owned();
        if !resuming && card.worktree.as_deref() != Some(cwd_str.as_str()) {
            self.git_changed();
        }
        prepared.worktree = Some(cwd_str.clone());
        let (branch, base_commit) = ops.workspace_head_meta(&cwd, &prepared);
        if let Some(target) = &pr_tracking
            && cwd != Path::new(&directory)
            && let Some(branch) = branch.as_deref().filter(|b| !b.is_empty())
        {
            ops.configure_pr_tracking(&cwd, branch, target)?;
        }
        let workspace = WorkspaceBinding {
            directory: directory.clone(),
            path: cwd_str,
            branch,
            base_commit,
            target_branch: project.target_branch.clone(),
        };
        if !resuming
            || card
                .workspace
                .as_ref()
                .is_none_or(|w| w.directory == directory)
        {
            self.store.lock().unwrap().write(|db| {
                let mut current: Card = db.get(&card.id)?;
                if current.workspace.as_ref() != Some(&workspace) {
                    if let Some(old) = current.workspace.replace(workspace.clone())
                        && old.directory != workspace.directory
                    {
                        current.workspace_history.push(old);
                        current.delivery = None;
                    }
                    current.worktree = Some(workspace.path.clone());
                    current.branch = workspace.branch.clone();
                    current.base_commit = workspace.base_commit.clone();
                    log(
                        db,
                        &current,
                        "workspace.prepared",
                        "system",
                        "Card workspace prepared",
                        Some(entry.id.clone()),
                        json!({"workspace":workspace}),
                        self.now_ms(),
                    )?;
                    db.save(&current)?;
                }
                Ok(())
            })?;
        }
        let card_events = self
            .store
            .lock()
            .unwrap()
            .db()
            .events_for_card(&prepared.id)?;
        let input = canban_context::capture_with_durability(
            &self.home,
            &project,
            &prepared,
            entry,
            snapshot,
            &card_events,
            self.fs_durability,
        )?;
        let (mut context, fresh) = self.store.lock().unwrap().write(|db| {
            let mut c = crate::sessions::conversation(db, card, &att.profile, self.now_ms())?;
            if resuming && att.provider_session_id.is_some() {
                c.provider_session_id = att.provider_session_id.clone();
            } else if !resuming
                && snapshot
                    .terminals
                    .iter()
                    .find(|t| t.id == c.id)
                    .and_then(|t| t.agent.as_ref())
                    .and_then(|a| a.directory.as_deref())
                    .is_some_and(|d| d != directory)
            {
                c.provider_session_id = None;
            }
            let fresh = c.provider_session_id.is_none();
            if fresh
                && att
                    .profile
                    .command()
                    .iter()
                    .any(|a| a.contains("{session_id}"))
            {
                c.provider_session_id = Some(self.next_uuid());
            }
            db.save(&c)?;
            Ok((c, fresh))
        })?;
        let mut updated_entry = entry.clone();
        let mut run = att.clone();
        run.workspace = Some(workspace);
        run.lifecycle = Lifecycle::default();
        if run.started_at.is_none() {
            run.started_at = Some(self.now_ms());
        }
        run.state = "starting".into();
        run.core_id = None;
        run.terminal = None;
        run.cwd = cwd.to_string_lossy().into_owned();
        run.input_path = input.clone();
        run.output_path = None;
        run.observed = None;
        run.error = None;
        run.provider_session_id = context.provider_session_id.clone();
        run.close_state.clear();
        run.turn_ended_at = None;
        run.response_path = None;
        run.completed_at = None;
        run.completion_turn = None;
        run.close_requested_at = None;
        run.connection_state.clear();
        updated_entry.agent = Some(run.clone());
        let run_dir_path = canban_context::run_dir(&self.home, &updated_entry);
        let endpoint = self.endpoint().to_string_lossy().into_owned();
        let step_ref = att
            .workflow_step
            .as_deref()
            .or_else(|| wf_run.as_ref().and_then(|r| r.step.as_deref()));
        let mut protected =
            crate::scripts::build_step_context_env(crate::scripts::StepEnvContext {
                cli: &self.cli,
                exec_home: &self.home,
                endpoint: &endpoint,
                project: &project,
                card: Some(card),
                workspace: run.workspace.as_ref().or(card.workspace.as_ref()),
                run_dir: &run_dir_path,
                workflow_run: wf_run.as_ref(),
                step_ref,
                script_env_file: None,
                script_output_file: None,
            });
        protected.insert(
            "CANBAN_SESSION_ID".into(),
            context.provider_session_id.clone().unwrap_or_default(),
        );
        // Do not misidentify a child invocation using its launching Agent's ID.
        protected.insert("CANBAN_PROFILE_ID".into(), att.profile.id.clone());
        let wf_env = wf_run.as_ref().map(|r| r.custom_env_for_step(step_ref));
        let resolved_env = self.resolve_runtime_env(
            Some(&att.profile),
            Some(&project),
            &protected,
            wf_env.as_ref(),
            Some(card.trust_level()),
        )?;
        run.applied_env = resolved_env.safe_workflow_env;
        run.applied_env_fingerprint = resolved_env.fingerprint;
        let env = resolved_env.env;
        let unset_keys = resolved_env.unset_keys;
        updated_entry.agent = Some(run.clone());
        self.store.lock().unwrap().write(|db| {
            let mut current: TerminalEntry = db.get(&entry.id)?;
            if let Some(cur_a) = &current.agent
                && cur_a.pending.is_some()
            {
                run.pending = cur_a.pending.clone();
            }
            current.agent = Some(run.clone());
            db.save(&current)
        })?;
        let client = self.herdr_client();
        let core_id = self.fresh_core_id()?;
        let labels = std::collections::BTreeMap::from([
            ("canban.project".into(), att.project_id.clone()),
            ("canban.card".into(), card.number.to_string()),
            ("canban.card_id".into(), att.card_id.clone()),
            ("canban.terminal".into(), entry.id.clone()),
        ]);
        let prompt = std::fs::read_to_string(self.home.join(input))?;
        let mut argv = canban_profiles::command(
            &att.profile,
            context.provider_session_id.as_deref(),
            fresh,
            &[
                ("home", &self.home.to_string_lossy()),
                ("cwd", &run.cwd),
                ("project_dir", &project.directory),
                ("prompt", &prompt),
                ("cli", &self.cli.to_string_lossy()),
            ],
        )?;
        let is_herdr_template = att
            .profile
            .preset
            .as_deref()
            .is_some_and(|s| s.starts_with("herdr:"));
        if !is_herdr_template {
            argv[0] = canban_profiles::executable_with_runner(
                &argv[0],
                &client.config.hc_env,
                self.exec_runner.as_ref(),
            );
        }
        let spec = canban_profiles::prepare_launch(canban_profiles::LaunchRequest {
            profile: Some(&att.profile),
            argv,
            env,
            cwd: run.cwd.clone(),
        })?;
        let env_policy = canban_exec::shell_env::LocalEnvPolicy::for_source_trust(
            client.config.terminal_env_mode.is_inherit(),
            Some(card.trust_level()),
        );
        let terminal = client.launch_with_policy_unset_and_size(
            spec.argv,
            &spec.cwd,
            spec.env,
            labels,
            env_policy,
            &unset_keys,
            Some(self.resolve_launch_terminal_size(None)),
        )?;
        let delivery_error = (|| -> Result<Option<String>> {
            self.check_failpoint(canban_types::FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB)?;
            let core_id = self.resolve_launched_core_id(core_id, &terminal);
            let terminal_address = strp(&terminal, "address")?.to_owned();
            run.core_id = Some(core_id.clone());
            run.terminal = Some(terminal_address.clone());
            let delivery_error = terminal
                .get("first_message")
                .filter(|v| v["sent"] == false)
                .map(|v| {
                    format!(
                        "Herdr did not deliver the initial task: {v}. Inspect this terminal before retrying."
                    )
                });
            run.observed = Some(canban_pty::observation(&terminal));
            run.lifecycle.observed_at = Some(self.now_ms());
            run.connection_state = "connected".into();
            run.state = "running".into();
            // Seed the in-memory inventory immediately so a runtime tick racing ahead
            // of Herdr's async "created" subscription event does not transiently mark
            // the freshly launched terminal missing/unavailable.
            {
                let mut inv = self.inventory.lock().unwrap();
                if inv.core == core_id {
                    inv.records
                        .entry(terminal_address.clone())
                        .or_insert_with(|| {
                            let mut seeded = terminal.clone();
                            seeded["address"] = json!(terminal_address);
                            if seeded["state"].is_null() {
                                seeded["state"] = json!("live");
                            }
                            if seeded["cwd"].is_null() {
                                seeded["cwd"] = json!(run.cwd);
                            }
                            seeded
                        });
                }
            }
            self.store.lock().unwrap().write(|db| {
                let mut current_entry: TerminalEntry = db.get(&entry.id)?;
                if let Some(current) = current_entry.agent.clone() {
                    if current.state != "starting" {
                        run.state = current.state;
                        run.completed_at = current.completed_at;
                        run.completion_turn = current.completion_turn;
                        run.close_state = current.close_state;
                        run.turn_ended_at = current.turn_ended_at;
                        run.error = current.error;
                    }
                    if current.provider_session_id.is_some() {
                        run.provider_session_id = current.provider_session_id;
                    }
                    if current.response_path.is_some() {
                        run.response_path = current.response_path;
                    }
                    if current.pending.is_some() {
                        run.pending = current.pending;
                    }
                }
                current_entry.agent = Some(run.clone());
                db.save(&current_entry)?;
                let c: Card = db.get(&att.card_id)?;
                log(
                    db,
                    &c,
                    "execution.started",
                    "system",
                    &format!("@{} started", att.profile.id),
                    Some(entry.id.clone()),
                    json!({"run_number":run.number,"terminal":run.terminal,"core_id":run.core_id,"directory":run.directory,"cwd":run.cwd}),
                    self.now_ms(),
                )
            })?;
            Ok(delivery_error)
        })()
        .map_err(|err| anyhow::Error::new(crate::LaunchReceiptUncertain(err)))?;
        self.store.lock().unwrap().write(|db| {
            for q in snapshot
                .questions
                .iter()
                .filter(|q| q.terminal_id.as_deref() == Some(&entry.id) && q.state == "pending")
            {
                let mut current: Question = db.get(&q.id)?;
                if current.state == "pending" {
                    current.state = "delivered".into();
                    db.save(&current)?;
                }
            }
            // A callback can have bound the provider ID before launch returned.
            context = db.get(&context.id)?;
            Ok(())
        })?;
        self.emit("execution", Some(att.card_id.clone()));
        if let Some(error) = delivery_error {
            bail!("{error}");
        }
        Ok(())
    }
    pub(super) fn launch_failed(
        &self,
        entry: &TerminalEntry,
        error: &str,
        receipt_uncertain: bool,
    ) -> Result<()> {
        let Some(att) = &entry.agent else {
            return Ok(());
        };
        let card_id = att.card_id.clone();
        self.store.lock().unwrap().write(|db| {
            let mut current_entry: TerminalEntry = db.get(&entry.id)?;
            let mut is_unknown = false;
            let mut run_num = att.number;
            if let Some(a) = &mut current_entry.agent {
                run_num = a.number;
                if !matches!(a.state.as_str(), "completed" | "backlog") {
                    a.state = if receipt_uncertain
                        || a.state == "unknown"
                        || a.terminal.is_none() && error.contains("timed out")
                    {
                        "unknown"
                    } else {
                        "failed"
                    }
                    .into();
                    a.error = Some(error.into());
                }
                is_unknown = a.state == "unknown";
                db.save(&current_entry)?;
            }
            let now_ms = self.now_ms();
            let mut c: Card = db.get(&card_id)?;
            if is_unknown || error.contains("undelivered work") {
                attention(db, &mut c, error, now_ms)?;
                if let Some(gate) = &mut c.human_gate
                    && gate.terminal_id.is_none()
                {
                    gate.terminal_id = Some(entry.id.clone());
                }
            }
            c.revision += 1;
            db.save(&c)?;
            log(
                db,
                &c,
                "execution.failed",
                "system",
                error,
                Some(entry.id.clone()),
                json!({"run_number":run_num}),
                now_ms,
            )
        })?;
        self.emit("execution", Some(card_id));
        Ok(())
    }

    /// Lists Herdr terminals either from fresh RPC (`fresh = true`) or the cached observer
    /// inventory first (`fresh = false`), falling back to the alternate source when unavailable.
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

    /// Drives cardless `WorkflowRun`s (`card_id: None`) paused at `waiting_agent` steps.
    pub(crate) fn pump_cardless_agents(&self) -> Result<()> {
        if !self.observer_running.load(Ordering::SeqCst) {
            return Ok(());
        }
        let runs: Vec<WorkflowRun> = {
            let store = self.store.lock().unwrap();
            store
                .db()
                .list::<WorkflowRun>()?
                .into_iter()
                .filter(|r| r.is_cardless() && r.active() && r.state == "waiting_agent")
                .collect()
        };
        if runs.is_empty() {
            return Ok(());
        }
        let config = self.config();
        let client = self.herdr_client_with_config(config.clone());
        for run in runs {
            let Some(step_id) = run.step.clone() else {
                continue;
            };
            let visit_str = run.visit.to_string();
            if let Some(meta) = run.inputs.get("agent_terminal").filter(|v| {
                v.is_object()
                    && v.get("step_id")
                        .and_then(|s| s.as_str())
                        .is_none_or(|s| s == step_id)
                    && v.get("visit")
                        .and_then(|visit| visit.as_u64())
                        .is_none_or(|visit| visit == u64::from(run.visit))
            }) {
                let Some(addr) = meta["address"].as_str() else {
                    continue;
                };
                let expected_core = meta["core_id"].as_str();
                if meta["orphan_kill_pending"].as_bool() == Some(true) {
                    if self.confirm_orphan_terminal_terminated(&client, addr, expected_core) {
                        let err_msg = meta["error"]
                            .as_str()
                            .unwrap_or("Cardless agent launch failed after spawning PTY");
                        let _ = self.store.lock().unwrap().write(|db| {
                            let mut current: WorkflowRun = db.get(&run.id)?;
                            if current.active()
                                && current.state == "waiting_agent"
                                && current.step.as_deref() == Some(&step_id)
                                && current.visit == run.visit
                            {
                                canban_workflow_engine::runtime::complete_cardless_agent_at(
                                    db,
                                    &mut current,
                                    json!({
                                        "error": err_msg,
                                        "message": err_msg,
                                        "terminal": addr,
                                        "orphan_terminated": true,
                                    }),
                                    "failed",
                                    self.now_ms(),
                                )?;
                            }
                            Ok(())
                        });
                        self.emit("application", None);
                        self.request_scripts();
                        self.wake_runtime();
                    }
                    continue;
                }
                let core_changed = expected_core.is_some_and(|cid| {
                    self.verified_core_id()
                        .ok()
                        .is_some_and(|actual| actual != cid)
                });
                let (finished, exit_code) = if core_changed {
                    (true, None)
                } else {
                    match client.get(addr) {
                        Ok(v) if v["state"] == "finished" => (true, v["exit_code"].as_i64()),
                        Ok(_) => (false, None),
                        Err(_) => (true, None),
                    }
                };
                if finished {
                    let report_state = if exit_code == Some(0) {
                        "completed"
                    } else {
                        "failed"
                    };
                    let output = json!({
                        "terminal": addr,
                        "exit_code": exit_code,
                    });
                    let _ = self.store.lock().unwrap().write(|db| {
                        let mut current: WorkflowRun = db.get(&run.id)?;
                        if current.active()
                            && current.state == "waiting_agent"
                            && current.step.as_deref() == Some(&step_id)
                            && current.visit == run.visit
                        {
                            canban_workflow_engine::runtime::complete_cardless_agent_at(
                                db,
                                &mut current,
                                output,
                                report_state,
                                self.now_ms(),
                            )?;
                        }
                        Ok(())
                    });
                    self.emit("application", None);
                    self.request_scripts();
                    self.wake_runtime();
                }
                continue;
            }

            // Before launching a fresh PTY, check whether an unrecorded live PTY for this
            // exact `(run.id, step_id, visit)` already exists in Herdr (e.g. abrupt crash
            // after `terminal.run` before SQLite persisted `agent_terminal`) and reattach.
            if let Some(existing_addr) = self.find_live_labeled_terminal(
                &client,
                false,
                "canban.workflow_run",
                &run.id,
                "canban.workflow_step",
                &step_id,
                "canban.workflow_visit",
                &visit_str,
            ) {
                let core_id = self.verified_core_id().ok();
                let attached = self.store.lock().unwrap().write(|db| {
                    let mut current: WorkflowRun = db.get(&run.id)?;
                    if current.active()
                        && current.state == "waiting_agent"
                        && current.step.as_deref() == Some(&step_id)
                        && current.visit == run.visit
                    {
                        let started_at = self.now_ms();
                        current.inputs["agent_terminal"] = json!({
                            "address": existing_addr,
                            "core_id": core_id,
                            "step_id": step_id,
                            "visit": run.visit,
                            "started_at": started_at,
                        });
                        current.updated_at = started_at;
                        db.save(&current)?;
                        return Ok(true);
                    }
                    Ok(false)
                });
                match attached {
                    Ok(true) => self.emit("application", None),
                    Ok(false) => {
                        let _ = self.confirm_orphan_terminal_terminated(
                            &client,
                            &existing_addr,
                            core_id.as_deref(),
                        );
                    }
                    Err(_) => {}
                }
                continue;
            }

            // Respect global `max_agents` capacity before launching a new cardless agent.
            let has_slot = self.snapshot().ok().is_some_and(|s| {
                canban_scheduler::active_count_at(&s, self.now_ms()) < config.scheduler.max_agents
            });
            if !has_slot {
                continue;
            }

            let pending = &run.inputs["pending_agent"];
            let requested_profile = pending["profile"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let instruction = pending["instruction"].as_str().unwrap_or("");
            let profile = requested_profile
                .and_then(|pid| config.profiles.iter().find(|p| p.id == pid))
                .or_else(|| {
                    config
                        .profiles
                        .iter()
                        .find(|p| p.id == config.default_agent)
                })
                .or_else(|| config.profiles.first())
                .cloned();
            let Some(profile) = profile else {
                let _ = self.store.lock().unwrap().write(|db| {
                    let mut current: WorkflowRun = db.get(&run.id)?;
                    canban_workflow_engine::runtime::complete_cardless_agent_at(
                        db,
                        &mut current,
                        json!({"error": "No configured agent profile", "message": "No configured agent profile"}),
                        "failed",
                        self.now_ms(),
                    )
                });
                continue;
            };

            let project = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                if is_global_project_id(&run.project_id) {
                    crate::scripts::global_workflow_project(&self.home)
                } else {
                    match db.get::<Project>(&run.project_id) {
                        Ok(p) => p,
                        Err(_) => continue,
                    }
                }
            };
            let run_dir = crate::scripts::cardless_run_dir(&self.home, &run.project_id, &run.id);
            let _ = std::fs::create_dir_all(&run_dir);
            let endpoint = self.endpoint().to_string_lossy().into_owned();
            let mut protected =
                crate::scripts::build_step_context_env(crate::scripts::StepEnvContext {
                    cli: &self.cli,
                    exec_home: &self.home,
                    endpoint: &endpoint,
                    project: &project,
                    card: None,
                    workspace: None,
                    run_dir: &run_dir,
                    workflow_run: Some(&run),
                    step_ref: Some(&step_id),
                    script_env_file: None,
                    script_output_file: None,
                });
            protected.insert("CANBAN_PROFILE_ID".into(), profile.id.clone());
            let wf_env = run.custom_env_for_step(Some(&step_id));
            let source_trust = crate::scripts::cardless_run_source_trust(&run);
            let Ok(resolved_env) = self.resolve_runtime_env(
                Some(&profile),
                Some(&project),
                &protected,
                Some(&wf_env),
                source_trust,
            ) else {
                continue;
            };
            let env = resolved_env.env;
            let unset_keys = resolved_env.unset_keys;

            let Ok(mut argv) = canban_profiles::command(
                &profile,
                None,
                true,
                &[
                    ("home", &self.home.to_string_lossy()),
                    ("cwd", &project.directory),
                    ("project_dir", &project.directory),
                    ("prompt", instruction),
                    ("cli", &self.cli.to_string_lossy()),
                ],
            ) else {
                continue;
            };
            let is_herdr_template = profile
                .preset
                .as_deref()
                .is_some_and(|s| s.starts_with("herdr:"));
            if !is_herdr_template {
                argv[0] = canban_profiles::executable_with_runner(
                    &argv[0],
                    &config.hc_env,
                    self.exec_runner.as_ref(),
                );
            }
            let Ok(spec) = canban_profiles::prepare_launch(canban_profiles::LaunchRequest {
                profile: Some(&profile),
                argv,
                env,
                cwd: project.directory.clone(),
            }) else {
                continue;
            };
            let env_policy = canban_exec::shell_env::LocalEnvPolicy::for_source_trust(
                config.terminal_env_mode.is_inherit(),
                source_trust,
            );
            let core_id = self.fresh_core_id().ok();
            let labels = std::collections::BTreeMap::from([
                ("canban.project".into(), run.project_id.clone()),
                ("canban.workflow_run".into(), run.id.clone()),
                ("canban.workflow_step".into(), step_id.clone()),
                ("canban.workflow_visit".into(), visit_str.clone()),
            ]);
            match client.launch_with_policy_unset_and_size(
                spec.argv,
                &spec.cwd,
                spec.env,
                labels,
                env_policy,
                &unset_keys,
                Some(self.resolve_launch_terminal_size(None)),
            ) {
                Ok(launched) => {
                    let core_id = core_id
                        .map(|cid| self.resolve_launched_core_id(cid, &launched))
                        .or_else(|| {
                            launched["core_id"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        });
                    let addr = launched["address"].as_str().unwrap_or("").to_owned();
                    let commit_res: Result<bool> = (|| {
                        self.check_failpoint(canban_types::FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB)?;
                        ensure!(
                            !addr.is_empty(),
                            "Cardless agent launch receipt has no terminal address"
                        );
                        let mut attached = false;
                        self.store.lock().unwrap().write(|db| {
                            let mut current: WorkflowRun = db.get(&run.id)?;
                            if current.active()
                                && current.state == "waiting_agent"
                                && current.step.as_deref() == Some(&step_id)
                                && current.visit == run.visit
                            {
                                let started_at = self.now_ms();
                                current.inputs["agent_terminal"] = json!({
                                    "address": addr,
                                    "core_id": core_id,
                                    "step_id": step_id,
                                    "visit": run.visit,
                                    "started_at": started_at,
                                });
                                current.updated_at = started_at;
                                db.save(&current)?;
                                attached = true;
                            }
                            Ok(())
                        })?;
                        Ok(attached)
                    })();
                    match commit_res {
                        Ok(true) => {
                            self.emit("application", None);
                        }
                        Ok(false) => {
                            let _ = self.confirm_orphan_terminal_terminated(
                                &client,
                                &addr,
                                core_id.as_deref(),
                            );
                        }
                        Err(e) => {
                            let msg = format!(
                                "Failed to record cardless agent `{step_id}` after launch: {e:#}"
                            );
                            if self.confirm_orphan_terminal_terminated(
                                &client,
                                &addr,
                                core_id.as_deref(),
                            ) {
                                let _ = self.store.lock().unwrap().write(|db| {
                                    let mut current: WorkflowRun = db.get(&run.id)?;
                                    if current.active()
                                        && current.state == "waiting_agent"
                                        && current.step.as_deref() == Some(&step_id)
                                        && current.visit == run.visit
                                    {
                                        canban_workflow_engine::runtime::complete_cardless_agent_at(
                                            db,
                                            &mut current,
                                            json!({
                                                "error": msg,
                                                "message": msg,
                                                "terminal": addr,
                                                "orphan_terminated": true,
                                            }),
                                            "failed",
                                            self.now_ms(),
                                        )?;
                                    }
                                    Ok(())
                                });
                            } else {
                                let _ = self.store.lock().unwrap().write(|db| {
                                    let mut current: WorkflowRun = db.get(&run.id)?;
                                    if current.active()
                                        && current.state == "waiting_agent"
                                        && current.step.as_deref() == Some(&step_id)
                                        && current.visit == run.visit
                                    {
                                        let started_at = self.now_ms();
                                        current.inputs["agent_terminal"] = json!({
                                            "address": addr,
                                            "core_id": core_id,
                                            "step_id": step_id,
                                            "visit": run.visit,
                                            "started_at": started_at,
                                            "orphan_kill_pending": true,
                                            "error": msg,
                                        });
                                        current.updated_at = started_at;
                                        db.save(&current)?;
                                    }
                                    Ok(())
                                });
                            }
                            self.emit("application", None);
                        }
                    }
                }
                Err(e) => {
                    let msg = format!("Failed to launch cardless agent `{step_id}`: {e:#}");
                    if let Some(orphan_addr) = self.find_live_labeled_terminal(
                        &client,
                        true,
                        "canban.workflow_run",
                        &run.id,
                        "canban.workflow_step",
                        &step_id,
                        "canban.workflow_visit",
                        &visit_str,
                    ) && !self.confirm_orphan_terminal_terminated(
                        &client,
                        &orphan_addr,
                        core_id.as_deref(),
                    ) {
                        let _ = self.store.lock().unwrap().write(|db| {
                            let mut current: WorkflowRun = db.get(&run.id)?;
                            if current.active()
                                && current.state == "waiting_agent"
                                && current.step.as_deref() == Some(&step_id)
                                && current.visit == run.visit
                            {
                                let started_at = self.now_ms();
                                current.inputs["agent_terminal"] = json!({
                                    "address": orphan_addr,
                                    "core_id": core_id,
                                    "step_id": step_id,
                                    "visit": run.visit,
                                    "started_at": started_at,
                                    "orphan_kill_pending": true,
                                    "error": msg,
                                });
                                current.updated_at = started_at;
                                db.save(&current)?;
                            }
                            Ok(())
                        });
                        self.emit("application", None);
                        continue;
                    }
                    let _ = self.store.lock().unwrap().write(|db| {
                        let mut current: WorkflowRun = db.get(&run.id)?;
                        if current.active()
                            && current.state == "waiting_agent"
                            && current.step.as_deref() == Some(&step_id)
                            && current.visit == run.visit
                        {
                            canban_workflow_engine::runtime::complete_cardless_agent_at(
                                db,
                                &mut current,
                                json!({"error": msg, "message": msg}),
                                "failed",
                                self.now_ms(),
                            )?;
                        }
                        Ok(())
                    });
                    self.emit("application", None);
                }
            }
        }
        Ok(())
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
    fn async_herdr_connect_relay_forwards_bytes_and_cleans_up_viewer_and_tcp_count() {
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
                "method": "herdr.connect",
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
