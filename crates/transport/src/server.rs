//! Server-side transport listeners (`Unix` and `Tcp`), `Noise_XX` E2EE handshake,
//! public-key / pairing-code / Tailscale WhoIs authentication, `transport.mux` (`yamux/1`)
//! session demultiplexing, and live device revocation enforcement.
use crate::{
    auth::{
        self, AuthorizedDeviceStore, NoiseAuthOutcome, PairingCodeStore, RevocationBus,
        TailscalePeerVerifier, TailscaleSessionRegistry,
    },
    framing::{
        AsyncIo, MAX_FRAME_BYTES, PrefixedStream, TransportStream, read_bounded_line,
        write_json_line_async,
    },
    noise::{NoiseKeypair, NoiseRngFactory, ServerHandshakeOutcome, server_handshake_xx},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::AsyncWriteExt;

pub struct ServerTransportConfig {
    pub home: PathBuf,
    pub server_id: String,
    pub api_version: u32,
    pub server_keypair: Arc<NoiseKeypair>,
    pub noise_rng: Arc<dyn NoiseRngFactory>,
    pub device_store: Arc<AuthorizedDeviceStore>,
    pub pairing_codes: Arc<PairingCodeStore>,
    pub revocations: RevocationBus,
    pub active_tcp_connections: Arc<AtomicUsize>,
    pub tailscale_verifier: Option<Arc<dyn TailscalePeerVerifier>>,
    pub tailscale_devices: Arc<TailscaleSessionRegistry>,
}

/// An authenticated bidirectional application stream handed to the server dispatcher.
pub struct AcceptedStream {
    pub stream: TransportStream,
    /// Present for authenticated non-mux TCP connections where frame 1 was read during auth.
    pub initial_request: Option<Value>,
    /// True if frame 1 on a non-mux TCP stream was followed immediately by pipelined bytes.
    pub has_pipelined_bytes: bool,
    pub device_id: Option<String>,
    /// Authenticated peer's base64url Noise X25519 static public key (`None` on Unix sockets).
    pub client_pubkey: Option<String>,
    /// True when the peer negotiated `"compression": "zstd"` during `transport.mux`.
    pub compress_zstd: bool,
    pub stop_rx: tokio::sync::watch::Receiver<bool>,
}

struct ActiveTcpConnGuard {
    counter: Arc<AtomicUsize>,
}

impl ActiveTcpConnGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self { counter }
    }
}

impl Drop for ActiveTcpConnGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn spawn_unix_listener<H, Fut>(
    handle: &tokio::runtime::Handle,
    listener: tokio::net::UnixListener,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    handler: H,
) where
    H: Fn(AcceptedStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let handler = Arc::new(handler);
    handle.spawn(async move {
        loop {
            if *stop_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = stop_rx.changed() => break,
                res = listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let h = handler.clone();
                            let conn_stop = stop_rx.clone();
                            tokio::spawn(async move {
                                h(AcceptedStream {
                                    stream: TransportStream::Unix(stream),
                                    initial_request: None,
                                    has_pipelined_bytes: false,
                                    device_id: None,
                                    client_pubkey: None,
                                    compress_zstd: false,
                                    stop_rx: conn_stop,
                                })
                                .await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });
}

pub fn spawn_tcp_listener<H, Fut>(
    handle: &tokio::runtime::Handle,
    listener: tokio::net::TcpListener,
    cfg: Arc<ServerTransportConfig>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    handler: H,
) where
    H: Fn(AcceptedStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let handler = Arc::new(handler);
    handle.spawn(async move {
        loop {
            if *stop_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = stop_rx.changed() => break,
                res = listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let _ = stream.set_nodelay(true);
                            let guard = ActiveTcpConnGuard::new(cfg.active_tcp_connections.clone());
                            let cfg = cfg.clone();
                            let h = handler.clone();
                            let conn_stop = stop_rx.clone();
                            tokio::spawn(async move {
                                let _guard = guard;
                                let peer_addr = stream.peer_addr().ok();
                                let _ = serve_authenticated_stream(
                                    stream, peer_addr, cfg, conn_stop, false, h,
                                )
                                .await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });
}

async fn wait_device_revoked(
    device_store: &Arc<AuthorizedDeviceStore>,
    revoke_rx: &mut tokio::sync::broadcast::Receiver<String>,
    device_id: &str,
    inline_auth: bool,
) {
    loop {
        match revoke_rx.recv().await {
            Ok(revoked_id) if revoked_id == device_id => return,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                if !device_id.starts_with("ts:") {
                    let valid = if inline_auth {
                        device_store.is_valid_device_id(device_id)
                    } else {
                        let store = device_store.clone();
                        let did = device_id.to_owned();
                        tokio::task::spawn_blocking(move || store.is_valid_device_id(&did))
                            .await
                            .unwrap_or(false)
                    };
                    if !valid {
                        return;
                    }
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            Ok(_) => {}
        }
    }
}

async fn send_rpc_error<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    id: &Value,
    code: i64,
    message: impl AsRef<str>,
) {
    let err_reply = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.as_ref(),
        }
    });
    let _ = write_json_line_async(writer, &err_reply).await;
}

async fn watch_stop_and_revocation(
    device_store: Arc<AuthorizedDeviceStore>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    mut revoke_rx: tokio::sync::broadcast::Receiver<String>,
    device_id: String,
    inline_auth: bool,
    conn_stop_tx: tokio::sync::watch::Sender<bool>,
) {
    if !*stop_rx.borrow() {
        tokio::select! {
            biased;
            _ = stop_rx.changed() => {}
            _ = wait_device_revoked(&device_store, &mut revoke_rx, &device_id, inline_auth) => {}
        }
    }
    let _ = conn_stop_tx.send(true);
}

/// Runs `Noise_XX` E2EE handshake, public-key / pairing-code / Tailscale WhoIs authentication,
/// `transport.mux` (`yamux/1`) upgrade, and live device revocation enforcement over an arbitrary
/// async byte stream (such as `tokio::net::TcpStream` or a simulated `turmoil::net::TcpStream`).
///
/// Set `inline_auth = true` in deterministic simulations to avoid `spawn_blocking` thread jitter.
pub async fn serve_authenticated_stream<S, H, Fut>(
    stream: S,
    peer_addr: Option<std::net::SocketAddr>,
    cfg: Arc<ServerTransportConfig>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    inline_auth: bool,
    handler: Arc<H>,
) -> Result<()>
where
    S: AsyncIo + 'static,
    H: Fn(AcceptedStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    if *stop_rx.borrow() {
        return Ok(());
    }

    let noise_stream = match server_handshake_xx(
        stream,
        &cfg.server_keypair,
        cfg.noise_rng.as_ref(),
        &mut stop_rx,
    )
    .await?
    {
        ServerHandshakeOutcome::Established(ns) => *ns,
        ServerHandshakeOutcome::RejectedLegacyPlaintext | ServerHandshakeOutcome::Closed => {
            return Ok(());
        }
    };

    let client_static = *noise_stream.remote_static();
    let client_pubkey_b64 = noise_stream.remote_pubkey_b64();

    const PRE_AUTH_MAX_FRAME_BYTES: usize = 64 * 1024;
    let first_frame_limit = if cfg.device_store.is_authorized_pubkey(&client_pubkey_b64) {
        MAX_FRAME_BYTES
    } else {
        PRE_AUTH_MAX_FRAME_BYTES
    };
    let (read_half, mut writer) = tokio::io::split(noise_stream);
    let mut reader = tokio::io::BufReader::new(read_half);
    let line_opt = tokio::select! {
        biased;
        _ = stop_rx.changed() => return Ok(()),
        res = tokio::time::timeout(Duration::from_secs(45), read_bounded_line(&mut reader, first_frame_limit)) => {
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
    let input: Value = serde_json::from_str(&line)?;
    let id = input["id"].clone();
    let method = input
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Missing string field: method"))?
        .to_owned();

    let device_store = cfg.device_store.clone();
    let pairing_codes = cfg.pairing_codes.clone();
    let ts_verifier = cfg.tailscale_verifier.clone();
    let ts_devices = cfg.tailscale_devices.clone();
    let auth_mode = input["params"]["auth_mode"]
        .as_str()
        .or_else(|| input["auth_mode"].as_str())
        .unwrap_or("key")
        .to_owned();
    let pairing_code = input["params"]["pairing_code"]
        .as_str()
        .or_else(|| input["pairing_code"].as_str())
        .map(str::to_owned);
    let device_name = input["params"]["device_name"].as_str().map(str::to_owned);
    let allow_pairing = method == "transport.mux";

    let auth_work = move || {
        auth::authenticate_noise_session(
            &auth::NoiseAuthContext {
                device_store: &device_store,
                pairing_codes: &pairing_codes,
                tailscale_verifier: ts_verifier.as_deref(),
                tailscale_devices: &ts_devices,
            },
            &auth::NoiseAuthPeer {
                peer_addr,
                client_static: &client_static,
                auth_mode: &auth_mode,
                pairing_code: pairing_code.as_deref(),
                device_name: device_name.as_deref(),
                allow_pairing,
            },
        )
    };

    let outcome = if inline_auth {
        auth_work()?
    } else {
        tokio::task::spawn_blocking(auth_work).await??
    };

    let (device_id, auth_kind) = match outcome {
        NoiseAuthOutcome::Authenticated {
            device_id,
            auth_kind,
        } => (device_id, auth_kind),
        NoiseAuthOutcome::Rejected { is_tailscale } => {
            let msg = if is_tailscale {
                "Tailscale authentication failed: ensure both devices are signed into the same personal Tailscale account"
            } else {
                "Authentication required: device key is not authorized on this host"
            };
            send_rpc_error(&mut writer, &id, -32001, msg).await;
            let _ = writer.shutdown().await;
            return Ok(());
        }
    };

    if method == "transport.mux" {
        if !reader.buffer().is_empty() {
            send_rpc_error(
                &mut writer,
                &id,
                -32000,
                "Unexpected bytes pipelined after transport.mux",
            )
            .await;
            return Ok(());
        }
        let protocol = input["params"]["protocol"].as_str().unwrap_or("yamux/1");
        if protocol != "yamux/1" {
            send_rpc_error(
                &mut writer,
                &id,
                -32000,
                format!("Unsupported mux protocol: {protocol}"),
            )
            .await;
            return Ok(());
        }
        let compress_zstd = input["params"]["compression"].as_str() == Some("zstd");
        let mut result = json!({
            "ready": true,
            "protocol": "yamux/1",
            "server_id": cfg.server_id,
            "server_pubkey": cfg.server_keypair.public_b64(),
            "api_version": cfg.api_version,
            "device_id": device_id,
            "auth_mode": auth_kind,
        });
        if compress_zstd {
            result["compression"] = json!("zstd");
        }
        let reply = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        tokio::time::timeout(
            Duration::from_secs(30),
            write_json_line_async(&mut writer, &reply),
        )
        .await??;

        let leftover = reader.buffer().to_vec();
        let inner = reader.into_inner().unsplit(writer);
        let peer = AuthenticatedPeer {
            device_id,
            client_pubkey: client_pubkey_b64,
            compress_zstd,
            inline_auth,
        };
        return handle_mux_session(
            PrefixedStream::new(leftover, inner),
            cfg,
            peer,
            stop_rx,
            handler,
        )
        .await;
    }

    let leftover = reader.buffer().to_vec();
    let has_pipelined_bytes = !leftover.is_empty();
    let inner = reader.into_inner().unsplit(writer);
    let peer = AuthenticatedPeer {
        device_id,
        client_pubkey: client_pubkey_b64,
        compress_zstd: false,
        inline_auth,
    };
    let (conn_stop_tx, conn_stop_rx) = tokio::sync::watch::channel(false);
    let watcher = tokio::spawn(watch_stop_and_revocation(
        cfg.device_store.clone(),
        stop_rx,
        cfg.revocations.subscribe(),
        peer.device_id.clone(),
        peer.inline_auth,
        conn_stop_tx,
    ));
    handler(peer.into_accepted_stream(
        TransportStream::boxed_prefixed(leftover, inner),
        Some(input),
        has_pipelined_bytes,
        conn_stop_rx,
    ))
    .await;
    watcher.abort();
    let _ = watcher.await;
    Ok(())
}

struct AuthenticatedPeer {
    device_id: String,
    client_pubkey: String,
    compress_zstd: bool,
    inline_auth: bool,
}

impl AuthenticatedPeer {
    fn into_accepted_stream(
        self,
        stream: TransportStream,
        initial_request: Option<Value>,
        has_pipelined_bytes: bool,
        stop_rx: tokio::sync::watch::Receiver<bool>,
    ) -> AcceptedStream {
        AcceptedStream {
            stream,
            initial_request,
            has_pipelined_bytes,
            device_id: Some(self.device_id),
            client_pubkey: Some(self.client_pubkey),
            compress_zstd: self.compress_zstd,
            stop_rx,
        }
    }

    fn accepted_mux_stream(
        &self,
        mux_stream: crate::mux::MuxStream,
        stop_rx: tokio::sync::watch::Receiver<bool>,
    ) -> AcceptedStream {
        AcceptedStream {
            stream: TransportStream::Mux(mux_stream),
            initial_request: None,
            has_pipelined_bytes: false,
            device_id: Some(self.device_id.clone()),
            client_pubkey: Some(self.client_pubkey.clone()),
            compress_zstd: self.compress_zstd,
            stop_rx,
        }
    }
}

async fn handle_mux_session<S, H, Fut>(
    stream: PrefixedStream<S>,
    cfg: Arc<ServerTransportConfig>,
    peer: AuthenticatedPeer,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    handler: Arc<H>,
) -> Result<()>
where
    S: AsyncIo + 'static,
    H: Fn(AcceptedStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut mux_server = crate::mux::accept_mux_with_options(stream, peer.inline_auth);
    let mut revoke_rx = cfg.revocations.subscribe();
    let (conn_stop_tx, conn_stop_rx) = tokio::sync::watch::channel(false);

    loop {
        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = stop_rx.changed() => break,
            _ = wait_device_revoked(&cfg.device_store, &mut revoke_rx, &peer.device_id, peer.inline_auth) => break,
            stream_opt = mux_server.next_stream() => {
                let Some(mux_stream) = stream_opt else {
                    break;
                };
                let h = handler.clone();
                let accepted = peer.accepted_mux_stream(mux_stream, conn_stop_rx.clone());
                tokio::spawn(async move {
                    h(accepted).await;
                });
            }
        }
    }

    let _ = conn_stop_tx.send(true);
    mux_server.close();
    Ok(())
}
