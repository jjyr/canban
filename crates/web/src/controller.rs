//! Managed WebUI gateway controller wired into `AppServer` (`canband`).

use crate::{
    DEFAULT_BIND, DEFAULT_PORT, GatewayBackend,
    cloudflare::{
        self, CloudflareTunnelFactory, CloudflareTunnelHandle, SystemCloudflareTunnelFactory,
    },
    router, tailscale,
};
use anyhow::{Context, Result};
use canban_app_server::{AppServer, WebGatewayController};
use canban_exec::CommandRunner;
use canban_types::{CloudflareTunnelState, WebServerStartConfig, WebServerStatus};
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

const WEB_SERVER_CONFIG_FILE: &str = "web_server.json";
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
const BIND_RETRY_ATTEMPTS: usize = 10;
const BIND_RETRY_DELAY: Duration = Duration::from_millis(100);
const CF_BACKOFF_SCHEDULE_MS: &[u64] = &[2_000, 4_000, 8_000, 16_000, 30_000];
const CF_POLL_INTERVAL_REAL: Duration = Duration::from_millis(50);
const CF_POLL_INTERVAL_SIM: Duration = Duration::from_millis(5);

pub(crate) fn cloudflare_backoff_ms(attempt: usize) -> u64 {
    let idx = attempt.min(CF_BACKOFF_SCHEDULE_MS.len() - 1);
    CF_BACKOFF_SCHEDULE_MS[idx]
}

fn bind_tcp_listener_with_retry(bind_target: &str) -> std::io::Result<std::net::TcpListener> {
    let mut attempt = 0usize;
    loop {
        match std::net::TcpListener::bind(bind_target) {
            Ok(listener) => return Ok(listener),
            Err(err)
                if err.kind() == std::io::ErrorKind::AddrInUse
                    && attempt + 1 < BIND_RETRY_ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(BIND_RETRY_DELAY);
            }
            Err(err) => return Err(err),
        }
    }
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedWebServerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub tailscale_serve: bool,
    #[serde(default)]
    pub cloudflare_tunnel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloudflare_url: Option<String>,
}

impl Default for PersistedWebServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            tailscale_serve: false,
            cloudflare_tunnel: false,
            cloudflare_url: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CloudflareLiveState {
    state: CloudflareTunnelState,
    error: Option<String>,
}

struct CloudflareSupervisorHandle {
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    done_rx: Option<std_mpsc::Receiver<()>>,
}

impl CloudflareSupervisorHandle {
    fn stop_and_wait(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.done_rx.take() {
            let _ = rx.recv_timeout(SHUTDOWN_WAIT_TIMEOUT);
        }
    }
}

struct DoneSignalGuard(Option<std_mpsc::SyncSender<()>>);

impl Drop for DoneSignalGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.try_send(());
        }
    }
}

struct ActiveTunnelGuard(Option<Box<dyn CloudflareTunnelHandle>>);

impl ActiveTunnelGuard {
    fn poll_connected(&self) -> bool {
        self.0.as_ref().is_some_and(|h| h.poll_connected())
    }

    fn try_wait(&self) -> Option<cloudflare::CloudflareExitStatus> {
        self.0.as_ref().and_then(|h| h.try_wait())
    }

    fn last_error(&self) -> Option<String> {
        self.0.as_ref().and_then(|h| h.last_error())
    }

    fn disarm(&mut self) {
        self.0 = None;
    }

    fn terminate(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.terminate();
        }
    }
}

impl Drop for ActiveTunnelGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

struct RunningGateway {
    port: u16,
    bind_addr: String,
    url: String,
    tailscale_serve: bool,
    tailscale_url: Option<String>,
    tailscale_active: Arc<AtomicBool>,
    cloudflare_tunnel: bool,
    cloudflare_url: Option<String>,
    cf_supervisor: Option<CloudflareSupervisorHandle>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    done_rx: Option<std_mpsc::Receiver<()>>,
    exited: Arc<AtomicBool>,
}

impl RunningGateway {
    fn stop_and_wait(&mut self) {
        if let Some(mut cf) = self.cf_supervisor.take() {
            cf.stop_and_wait();
        }
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.done_rx.take() {
            let _ = rx.recv_timeout(SHUTDOWN_WAIT_TIMEOUT);
        }
    }
}

struct LiveWebGatewayInner {
    config: PersistedWebServerConfig,
    running: Option<RunningGateway>,
    last_error: Option<String>,
    dedicated_rt: Option<tokio::runtime::Runtime>,
}

/// Production [`WebGatewayController`] managing an in-process Axum WebUI server,
/// optional `tailscale serve` HTTPS proxy, optional Cloudflare Named Tunnel (`cloudflared`),
/// and `web_server.json` persistence.
pub struct LiveWebGatewayController {
    server: Arc<AppServer>,
    exec_runner: Arc<dyn CommandRunner>,
    cloudflare_factory: Arc<dyn CloudflareTunnelFactory>,
    data_dir: PathBuf,
    runtime: Option<tokio::runtime::Handle>,
    cf_live: Arc<Mutex<CloudflareLiveState>>,
    /// Serializes `start()`, `stop()`, and token-change transitions while keeping `inner`
    /// unlocked during I/O so `status()` never blocks.
    lifecycle_lock: Mutex<()>,
    inner: Mutex<LiveWebGatewayInner>,
}

impl LiveWebGatewayController {
    pub fn new(
        server: Arc<AppServer>,
        exec_runner: Arc<dyn CommandRunner>,
        data_dir: PathBuf,
    ) -> Self {
        let runtime = server.runtime_handle();
        let factory: Arc<dyn CloudflareTunnelFactory> =
            Arc::new(SystemCloudflareTunnelFactory::new(exec_runner.clone()));
        Self::with_cloudflare_factory(server, exec_runner, data_dir, runtime, factory)
    }

    pub fn with_runtime(
        server: Arc<AppServer>,
        exec_runner: Arc<dyn CommandRunner>,
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let factory: Arc<dyn CloudflareTunnelFactory> =
            Arc::new(SystemCloudflareTunnelFactory::new(exec_runner.clone()));
        Self::with_cloudflare_factory(server, exec_runner, data_dir, Some(runtime), factory)
    }

    pub fn with_cloudflare_factory(
        server: Arc<AppServer>,
        exec_runner: Arc<dyn CommandRunner>,
        data_dir: PathBuf,
        runtime: Option<tokio::runtime::Handle>,
        cloudflare_factory: Arc<dyn CloudflareTunnelFactory>,
    ) -> Self {
        let config = load_persisted_config(&data_dir);
        Self {
            server,
            exec_runner,
            cloudflare_factory,
            data_dir,
            runtime,
            cf_live: Arc::new(Mutex::new(CloudflareLiveState::default())),
            lifecycle_lock: Mutex::new(()),
            inner: Mutex::new(LiveWebGatewayInner {
                config,
                running: None,
                last_error: None,
                dedicated_rt: None,
            }),
        }
    }

    /// Starts the WebUI gateway on daemon boot if `web_server.json` has `enabled: true`.
    pub fn auto_start_if_enabled(&self) -> Result<Option<WebServerStatus>> {
        let cfg = { self.inner.lock().unwrap().config.clone() };
        if !cfg.enabled {
            return Ok(None);
        }
        let status = self.start(WebServerStartConfig {
            port: Some(cfg.port),
            tailscale_serve: cfg.tailscale_serve,
            cloudflare_tunnel: Some(cfg.cloudflare_tunnel),
            cloudflare_url: cfg.cloudflare_url,
        })?;
        Ok(Some(status))
    }

    fn runtime_handle_locked(
        &self,
        inner: &mut LiveWebGatewayInner,
    ) -> Result<tokio::runtime::Handle> {
        if let Some(handle) = self.runtime.clone() {
            return Ok(handle);
        }
        if let Some(handle) = self.server.runtime_handle() {
            return Ok(handle);
        }
        if let Some(rt) = inner.dedicated_rt.as_ref() {
            return Ok(rt.handle().clone());
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("canban-web")
            .build()
            .context("Failed to create WebUI gateway runtime")?;
        let handle = rt.handle().clone();
        inner.dedicated_rt = Some(rt);
        Ok(handle)
    }

    fn set_cf_live(&self, state: CloudflareTunnelState, error: Option<String>) {
        if let Ok(mut live) = self.cf_live.lock() {
            live.state = state;
            live.error = error;
        }
    }

    fn start_cloudflare_supervisor(
        &self,
        handle: &tokio::runtime::Handle,
        cloudflare_url: Option<&str>,
    ) -> Option<CloudflareSupervisorHandle> {
        if !self.cloudflare_factory.is_available() {
            self.set_cf_live(
                CloudflareTunnelState::Error,
                Some("cloudflared not found".to_owned()),
            );
            return None;
        }

        let token_opt = match self.server.load_cloudflare_tunnel_token() {
            Ok(opt) => opt,
            Err(err) => {
                self.set_cf_live(
                    CloudflareTunnelState::Error,
                    Some(format!("Failed to load Cloudflare Tunnel token: {err}")),
                );
                return None;
            }
        };

        let has_url = cloudflare_url.is_some_and(|u| !u.trim().is_empty());
        let has_token = token_opt.as_ref().is_some_and(|t| !t.trim().is_empty());
        match (has_url, has_token) {
            (false, false) => {
                self.set_cf_live(
                    CloudflareTunnelState::Error,
                    Some("Cloudflare Tunnel URL and token are required".to_owned()),
                );
                return None;
            }
            (false, true) => {
                self.set_cf_live(
                    CloudflareTunnelState::Error,
                    Some("Cloudflare Tunnel URL is required".to_owned()),
                );
                return None;
            }
            (true, false) => {
                self.set_cf_live(
                    CloudflareTunnelState::Error,
                    Some("Cloudflare Tunnel token is required".to_owned()),
                );
                return None;
            }
            (true, true) => {}
        }

        self.set_cf_live(CloudflareTunnelState::Starting, None);

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std_mpsc::sync_channel::<()>(1);
        let server = self.server.clone();
        let factory = self.cloudflare_factory.clone();
        let cf_live = self.cf_live.clone();
        let poll_interval = if self.exec_runner.is_system() {
            CF_POLL_INTERVAL_REAL
        } else {
            CF_POLL_INTERVAL_SIM
        };
        let mut server_stop_rx = self.server.stop_receiver();

        handle.spawn(async move {
            let _done_guard = DoneSignalGuard(Some(done_tx));
            let clock = server.clock().clone();
            let mut attempt: usize = 0;

            loop {
                if *server_stop_rx.borrow() || shutdown_rx.try_recv().is_ok() {
                    return;
                }

                let token = match server.load_cloudflare_tunnel_token() {
                    Ok(Some(tok)) if !tok.trim().is_empty() => tok,
                    Ok(_) => {
                        if let Ok(mut live) = cf_live.lock() {
                            live.state = CloudflareTunnelState::Error;
                            live.error = Some("Cloudflare Tunnel token is required".to_owned());
                        }
                        return;
                    }
                    Err(err) => {
                        if let Ok(mut live) = cf_live.lock() {
                            live.state = CloudflareTunnelState::Error;
                            live.error =
                                Some(format!("Failed to load Cloudflare Tunnel token: {err}"));
                        }
                        return;
                    }
                };

                if attempt == 0
                    && let Ok(mut live) = cf_live.lock()
                {
                    live.state = CloudflareTunnelState::Starting;
                    live.error = None;
                }

                let child = match factory.spawn_named(&token) {
                    Ok(child) => child,
                    Err(err) => {
                        let msg = format!("{err:#}");
                        if cloudflare::is_fatal_auth_log_line(&msg) {
                            if let Ok(mut live) = cf_live.lock() {
                                live.state = CloudflareTunnelState::Error;
                                live.error = Some(msg);
                            }
                            return;
                        }
                        if let Ok(mut live) = cf_live.lock() {
                            live.state = CloudflareTunnelState::Reconnecting;
                            live.error = Some(msg);
                        }
                        let delay_ms = cloudflare_backoff_ms(attempt);
                        attempt = attempt.saturating_add(1);
                        let deadline_ms = clock.now_ms().saturating_add(delay_ms);
                        while clock.now_ms() < deadline_ms {
                            tokio::select! {
                                _ = &mut shutdown_rx => return,
                                _ = server_stop_rx.changed() => return,
                                _ = tokio::time::sleep(poll_interval) => {}
                            }
                        }
                        continue;
                    }
                };

                let mut guard = ActiveTunnelGuard(Some(child));
                let mut marked_connected = false;

                loop {
                    if !marked_connected && guard.poll_connected() {
                        marked_connected = true;
                        attempt = 0;
                        if let Ok(mut live) = cf_live.lock() {
                            live.state = CloudflareTunnelState::Connected;
                            live.error = None;
                        }
                    }

                    if let Some(exit) = guard.try_wait() {
                        let fallback_err = guard.last_error();
                        guard.disarm();
                        let msg =
                            exit.message
                                .or(fallback_err)
                                .unwrap_or_else(|| match exit.code {
                                    Some(code) => format!("cloudflared exited with code {code}"),
                                    None => "cloudflared exited unexpectedly".to_owned(),
                                });
                        if exit.fatal_auth_error || cloudflare::is_fatal_auth_log_line(&msg) {
                            if let Ok(mut live) = cf_live.lock() {
                                live.state = CloudflareTunnelState::Error;
                                live.error = Some(msg);
                            }
                            return;
                        }
                        if let Ok(mut live) = cf_live.lock() {
                            live.state = CloudflareTunnelState::Reconnecting;
                            live.error = Some(msg);
                        }
                        let delay_ms = cloudflare_backoff_ms(attempt);
                        attempt = attempt.saturating_add(1);
                        let deadline_ms = clock.now_ms().saturating_add(delay_ms);
                        while clock.now_ms() < deadline_ms {
                            tokio::select! {
                                _ = &mut shutdown_rx => return,
                                _ = server_stop_rx.changed() => return,
                                _ = tokio::time::sleep(poll_interval) => {}
                            }
                        }
                        break;
                    }

                    tokio::select! {
                        _ = &mut shutdown_rx => {
                            guard.terminate();
                            return;
                        }
                        _ = server_stop_rx.changed() => {
                            guard.terminate();
                            return;
                        }
                        _ = tokio::time::sleep(poll_interval) => {}
                    }
                }
            }
        });

        Some(CloudflareSupervisorHandle {
            shutdown_tx: Some(shutdown_tx),
            done_rx: Some(done_rx),
        })
    }

    fn status_from_inner(&self, inner: &mut LiveWebGatewayInner) -> WebServerStatus {
        if let Some(r) = inner.running.as_ref()
            && r.exited.load(Ordering::SeqCst)
        {
            inner.running = None;
        }
        let cloudflared_available = self.cloudflare_factory.is_available();
        let cloudflare_token_configured = self.server.has_cloudflare_tunnel_token();
        let cf_live = self.cf_live.lock().unwrap().clone();

        if let Some(r) = inner.running.as_ref() {
            let (cloudflare_state, cloudflare_error) = if r.cloudflare_tunnel {
                (cf_live.state, cf_live.error)
            } else {
                (CloudflareTunnelState::Stopped, None)
            };
            WebServerStatus {
                running: true,
                port: r.port,
                bind_addr: r.bind_addr.clone(),
                url: Some(r.url.clone()),
                tailscale_serve: r.tailscale_serve,
                tailscale_url: r.tailscale_url.clone(),
                cloudflare_tunnel: r.cloudflare_tunnel,
                cloudflare_state,
                cloudflare_url: r.cloudflare_url.clone(),
                cloudflare_error,
                cloudflared_available,
                cloudflare_token_configured,
                error: inner.last_error.clone(),
            }
        } else {
            WebServerStatus {
                running: false,
                port: inner.config.port,
                bind_addr: DEFAULT_BIND.to_owned(),
                url: None,
                tailscale_serve: inner.config.tailscale_serve,
                tailscale_url: None,
                cloudflare_tunnel: inner.config.cloudflare_tunnel,
                cloudflare_state: CloudflareTunnelState::Stopped,
                cloudflare_url: inner.config.cloudflare_url.clone(),
                cloudflare_error: None,
                cloudflared_available,
                cloudflare_token_configured,
                error: inner.last_error.clone(),
            }
        }
    }
}

impl Drop for LiveWebGatewayController {
    fn drop(&mut self) {
        let mut old_running = None;
        let mut dedicated_rt = None;
        if let Ok(mut inner) = self.inner.lock() {
            old_running = inner.running.take();
            dedicated_rt = inner.dedicated_rt.take();
        }
        if let Some(mut running) = old_running {
            running.stop_and_wait();
        }
        if let Some(rt) = dedicated_rt {
            if tokio::runtime::Handle::try_current().is_ok() {
                let _ = std::thread::spawn(move || {
                    rt.shutdown_timeout(Duration::from_secs(1));
                })
                .join();
            } else {
                rt.shutdown_timeout(Duration::from_secs(1));
            }
        }
    }
}

impl WebGatewayController for LiveWebGatewayController {
    fn status(&self) -> WebServerStatus {
        let mut inner = self.inner.lock().unwrap();
        self.status_from_inner(&mut inner)
    }

    fn start(&self, cfg: WebServerStartConfig) -> Result<WebServerStatus> {
        let _lifecycle = self.lifecycle_lock.lock().unwrap();
        let requested_ts = cfg.tailscale_serve;

        // Validate explicitly supplied Cloudflare URL before mutating any state.
        let explicit_cf_url = match cfg.cloudflare_url.as_deref() {
            Some(raw) if raw.trim().is_empty() => Some(None),
            Some(raw) => Some(Some(cloudflare::normalize_public_url(raw)?)),
            None => None,
        };

        // Resolve desired config and check if already running on the same port.
        let mut old_running_to_stop: Option<RunningGateway> = None;
        let mut old_cf_to_stop: Option<CloudflareSupervisorHandle> = None;
        let (
            existing_same_port,
            ts_needs_update,
            cf_needs_update,
            requested_cf,
            requested_cf_url,
            handle_for_same_port,
        ) = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(r) = inner.running.as_ref()
                && r.exited.load(Ordering::SeqCst)
            {
                inner.running = None;
            }
            let target_port = cfg
                .port
                .filter(|&p| p > 0)
                .unwrap_or(inner.config.port)
                .max(1);
            let requested_cf = cfg
                .cloudflare_tunnel
                .unwrap_or(inner.config.cloudflare_tunnel);
            let requested_cf_url = match explicit_cf_url {
                Some(url_opt) => url_opt,
                None => inner.config.cloudflare_url.clone(),
            };

            if let Some(r) = inner.running.as_mut() {
                if r.port == target_port {
                    let ts_changed = r.tailscale_serve != requested_ts;
                    let cf_state = self.cf_live.lock().unwrap().state;
                    let cf_changed = r.cloudflare_tunnel != requested_cf
                        || r.cloudflare_url != requested_cf_url
                        || (requested_cf
                            && (r.cf_supervisor.is_none()
                                || matches!(
                                    cf_state,
                                    CloudflareTunnelState::Stopped | CloudflareTunnelState::Error
                                )));
                    if !ts_changed && !cf_changed {
                        inner.config = PersistedWebServerConfig {
                            enabled: true,
                            port: r.port,
                            tailscale_serve: r.tailscale_serve,
                            cloudflare_tunnel: requested_cf,
                            cloudflare_url: requested_cf_url,
                        };
                        let _ = save_persisted_config(&self.data_dir, &inner.config);
                        return Ok(self.status_from_inner(&mut inner));
                    }
                    let port = r.port;
                    if cf_changed {
                        old_cf_to_stop = r.cf_supervisor.take();
                    }
                    let handle = if cf_changed && requested_cf {
                        Some(self.runtime_handle_locked(&mut inner)?)
                    } else {
                        None
                    };
                    (
                        Some(port),
                        ts_changed,
                        cf_changed,
                        requested_cf,
                        requested_cf_url,
                        handle,
                    )
                } else {
                    old_running_to_stop = inner.running.take();
                    (None, false, false, requested_cf, requested_cf_url, None)
                }
            } else {
                (None, false, false, requested_cf, requested_cf_url, None)
            }
        };

        // Fast path: already bound on the same port, toggling Tailscale Serve and/or Cloudflare Tunnel orthogonally.
        if let Some(port) = existing_same_port {
            let ts_result = if ts_needs_update {
                Some(if requested_ts {
                    match tailscale::enable_tailscale_serve(self.exec_runner.as_ref(), port) {
                        Ok(url) => (true, Some(url), None),
                        Err(err) => (false, None, Some(format!("{err:#}"))),
                    }
                } else {
                    let _ = tailscale::disable_tailscale_serve(self.exec_runner.as_ref());
                    (false, None, None)
                })
            } else {
                None
            };

            let new_cf_supervisor = if cf_needs_update {
                if let Some(mut old_cf) = old_cf_to_stop {
                    old_cf.stop_and_wait();
                }
                if requested_cf {
                    let handle = handle_for_same_port
                        .as_ref()
                        .context("Missing WebUI gateway runtime handle")?;
                    self.start_cloudflare_supervisor(handle, requested_cf_url.as_deref())
                } else {
                    self.set_cf_live(CloudflareTunnelState::Stopped, None);
                    None
                }
            } else {
                None
            };

            let mut inner = self.inner.lock().unwrap();
            let mut next_last_error: Option<Option<String>> = None;
            if let Some(r) = inner.running.as_mut() {
                if let Some((ts_active, ts_url, ts_err)) = ts_result {
                    r.tailscale_serve = ts_active;
                    r.tailscale_url = ts_url;
                    r.tailscale_active.store(ts_active, Ordering::SeqCst);
                    next_last_error = Some(ts_err);
                }
                if cf_needs_update {
                    r.cloudflare_tunnel = requested_cf;
                    r.cloudflare_url = requested_cf_url.clone();
                    r.cf_supervisor = new_cf_supervisor;
                }
            }
            if let Some(ts_err) = next_last_error {
                inner.last_error = ts_err;
            }
            inner.config = PersistedWebServerConfig {
                enabled: true,
                port,
                tailscale_serve: requested_ts,
                cloudflare_tunnel: requested_cf,
                cloudflare_url: requested_cf_url,
            };
            save_persisted_config(&self.data_dir, &inner.config)?;
            return Ok(self.status_from_inner(&mut inner));
        }

        // If restarting on a different port, wait for the old listener and tunnel to drop, and tear down stale Tailscale Serve if needed.
        if let Some(mut old) = old_running_to_stop {
            let old_had_ts = old.tailscale_active.swap(false, Ordering::SeqCst);
            old.stop_and_wait();
            if old_had_ts && !requested_ts {
                let _ = tailscale::disable_tailscale_serve(self.exec_runner.as_ref());
            }
        }

        // Bind a fresh TCP listener synchronously so port errors surface immediately without blocking Tokio.
        let target_port = {
            let inner = self.inner.lock().unwrap();
            cfg.port
                .filter(|&p| p > 0)
                .unwrap_or(inner.config.port)
                .max(1)
        };
        let bind_target = format!("{DEFAULT_BIND}:{target_port}");
        let std_listener = bind_tcp_listener_with_retry(&bind_target).map_err(|err| {
            let msg = format!("Failed to bind Canban WebUI gateway on {bind_target}: {err}");
            if let Ok(mut inner) = self.inner.lock() {
                inner.last_error = Some(msg.clone());
            }
            anyhow::anyhow!(msg)
        })?;
        std_listener
            .set_nonblocking(true)
            .context("Failed to set WebUI listener non-blocking")?;
        let local_addr = std_listener.local_addr()?;
        let actual_port = local_addr.port();
        let bind_addr = local_addr.ip().to_string();
        let local_url = format!("http://{local_addr}");

        let handle = {
            let mut inner = self.inner.lock().unwrap();
            self.runtime_handle_locked(&mut inner)?
        };

        let app = router(GatewayBackend::InProcess(self.server.clone()), None);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std_mpsc::sync_channel::<()>(1);
        let mut server_stop_rx = self.server.stop_receiver();
        let exited = Arc::new(AtomicBool::new(false));
        let exited_task = exited.clone();
        let tailscale_active = Arc::new(AtomicBool::new(false));

        handle.spawn(async move {
            {
                if let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) {
                    let _ = axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .with_graceful_shutdown(async move {
                        tokio::select! {
                            _ = shutdown_rx => {}
                            _ = server_stop_rx.changed() => {}
                        }
                    })
                    .await;
                }
                // `listener` is dropped here before signaling `done_tx`.
            }
            exited_task.store(true, Ordering::SeqCst);
            let _ = done_tx.try_send(());
        });

        let (ts_active, ts_url, ts_err) = if requested_ts {
            match tailscale::enable_tailscale_serve(self.exec_runner.as_ref(), actual_port) {
                Ok(url) => (true, Some(url), None),
                Err(err) => (false, None, Some(format!("{err:#}"))),
            }
        } else {
            (false, None, None)
        };
        tailscale_active.store(ts_active, Ordering::SeqCst);

        let cf_supervisor = if requested_cf {
            self.start_cloudflare_supervisor(&handle, requested_cf_url.as_deref())
        } else {
            self.set_cf_live(CloudflareTunnelState::Stopped, None);
            None
        };

        let mut inner = self.inner.lock().unwrap();
        inner.running = Some(RunningGateway {
            port: actual_port,
            bind_addr,
            url: local_url,
            tailscale_serve: ts_active,
            tailscale_url: ts_url,
            tailscale_active,
            cloudflare_tunnel: requested_cf,
            cloudflare_url: requested_cf_url.clone(),
            cf_supervisor,
            shutdown_tx: Some(shutdown_tx),
            done_rx: Some(done_rx),
            exited,
        });
        inner.last_error = ts_err;
        inner.config = PersistedWebServerConfig {
            enabled: true,
            port: actual_port,
            tailscale_serve: requested_ts,
            cloudflare_tunnel: requested_cf,
            cloudflare_url: requested_cf_url,
        };
        save_persisted_config(&self.data_dir, &inner.config)?;
        Ok(self.status_from_inner(&mut inner))
    }

    fn stop(&self) -> Result<WebServerStatus> {
        let _lifecycle = self.lifecycle_lock.lock().unwrap();
        let running = { self.inner.lock().unwrap().running.take() };
        if let Some(mut r) = running {
            let disable_ts = r.tailscale_active.swap(false, Ordering::SeqCst);
            r.stop_and_wait();
            if disable_ts {
                let _ = tailscale::disable_tailscale_serve(self.exec_runner.as_ref());
            }
        }
        self.set_cf_live(CloudflareTunnelState::Stopped, None);
        let mut inner = self.inner.lock().unwrap();
        inner.last_error = None;
        inner.config.enabled = false;
        save_persisted_config(&self.data_dir, &inner.config)?;
        Ok(self.status_from_inner(&mut inner))
    }

    fn on_cloudflare_token_changed(&self) {
        let _lifecycle = self.lifecycle_lock.lock().unwrap();
        let (old_cf, cf_url, handle) = {
            let mut inner = self.inner.lock().unwrap();
            let Some(r) = inner.running.as_mut() else {
                return;
            };
            if r.exited.load(Ordering::SeqCst) || !r.cloudflare_tunnel {
                return;
            }
            let old_cf = r.cf_supervisor.take();
            let cf_url = r.cloudflare_url.clone();
            let Ok(handle) = self.runtime_handle_locked(&mut inner) else {
                return;
            };
            (old_cf, cf_url, handle)
        };

        if let Some(mut cf) = old_cf {
            cf.stop_and_wait();
        }
        let new_cf = self.start_cloudflare_supervisor(&handle, cf_url.as_deref());
        let mut inner = self.inner.lock().unwrap();
        if let Some(r) = inner.running.as_mut()
            && r.cloudflare_tunnel
        {
            r.cf_supervisor = new_cf;
        } else if let Some(mut cf) = new_cf {
            drop(inner);
            cf.stop_and_wait();
        }
    }
}

pub fn load_persisted_config(data_dir: &Path) -> PersistedWebServerConfig {
    std::fs::read(data_dir.join(WEB_SERVER_CONFIG_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_persisted_config(data_dir: &Path, cfg: &PersistedWebServerConfig) -> Result<()> {
    canban_updater::atomic(
        &data_dir.join(WEB_SERVER_CONFIG_FILE),
        &serde_json::to_vec_pretty(cfg)?,
    )
}
