//! Managed WebUI gateway controller wired into `AppServer` (`canband`).

use crate::{DEFAULT_BIND, DEFAULT_PORT, GatewayBackend, router, tailscale};
use anyhow::{Context, Result};
use canban_app_server::{AppServer, WebGatewayController};
use canban_exec::CommandRunner;
use canban_types::{WebServerStartConfig, WebServerStatus};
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
}

impl Default for PersistedWebServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            tailscale_serve: false,
        }
    }
}

struct RunningGateway {
    port: u16,
    bind_addr: String,
    url: String,
    tailscale_serve: bool,
    tailscale_url: Option<String>,
    tailscale_active: Arc<AtomicBool>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    done_rx: Option<std_mpsc::Receiver<()>>,
    exited: Arc<AtomicBool>,
}

impl RunningGateway {
    fn stop_and_wait(&mut self) {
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
/// optional `tailscale serve` HTTPS proxy, and `web_server.json` persistence.
pub struct LiveWebGatewayController {
    server: Arc<AppServer>,
    exec_runner: Arc<dyn CommandRunner>,
    data_dir: PathBuf,
    runtime: Option<tokio::runtime::Handle>,
    /// Serializes `start()` and `stop()` transitions while keeping `inner`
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
        let config = load_persisted_config(&data_dir);
        Self {
            server,
            exec_runner,
            data_dir,
            runtime,
            lifecycle_lock: Mutex::new(()),
            inner: Mutex::new(LiveWebGatewayInner {
                config,
                running: None,
                last_error: None,
                dedicated_rt: None,
            }),
        }
    }

    pub fn with_runtime(
        server: Arc<AppServer>,
        exec_runner: Arc<dyn CommandRunner>,
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let config = load_persisted_config(&data_dir);
        Self {
            server,
            exec_runner,
            data_dir,
            runtime: Some(runtime),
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
        })?;
        Ok(Some(status))
    }

    fn runtime_handle_locked(
        &self,
        inner: &mut LiveWebGatewayInner,
    ) -> Result<tokio::runtime::Handle> {
        if let Some(handle) = self.server.runtime_handle() {
            return Ok(handle);
        }
        if let Some(handle) = self.runtime.clone() {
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

    fn status_from_inner(inner: &mut LiveWebGatewayInner) -> WebServerStatus {
        if let Some(r) = inner.running.as_ref()
            && r.exited.load(Ordering::SeqCst)
        {
            inner.running = None;
        }
        if let Some(r) = inner.running.as_ref() {
            WebServerStatus {
                running: true,
                port: r.port,
                bind_addr: r.bind_addr.clone(),
                url: Some(r.url.clone()),
                tailscale_serve: r.tailscale_serve,
                tailscale_url: r.tailscale_url.clone(),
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
            let disable_ts = running.tailscale_active.swap(false, Ordering::SeqCst);
            running.stop_and_wait();
            if disable_ts {
                let _ = tailscale::disable_tailscale_serve(self.exec_runner.as_ref());
            }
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
        Self::status_from_inner(&mut inner)
    }

    fn start(&self, cfg: WebServerStartConfig) -> Result<WebServerStatus> {
        let _lifecycle = self.lifecycle_lock.lock().unwrap();
        let requested_ts = cfg.tailscale_serve;

        // Check if already running and whether only tailscale_serve needs updating or a restart is needed.
        let mut old_running_to_stop: Option<RunningGateway> = None;
        let existing_same_port = {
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
            if let Some(r) = inner.running.as_ref() {
                if r.port == target_port && r.tailscale_serve == requested_ts {
                    inner.config = PersistedWebServerConfig {
                        enabled: true,
                        port: r.port,
                        tailscale_serve: r.tailscale_serve,
                    };
                    let _ = save_persisted_config(&self.data_dir, &inner.config);
                    return Ok(Self::status_from_inner(&mut inner));
                }
                if r.port == target_port {
                    Some(r.port)
                } else {
                    old_running_to_stop = inner.running.take();
                    None
                }
            } else {
                None
            }
        };

        // Fast path: already bound on the same port, only toggling Tailscale Serve.
        if let Some(port) = existing_same_port {
            let (ts_active, ts_url, ts_err) = if requested_ts {
                match tailscale::enable_tailscale_serve(self.exec_runner.as_ref(), port) {
                    Ok(url) => (true, Some(url), None),
                    Err(err) => (false, None, Some(format!("{err:#}"))),
                }
            } else {
                let _ = tailscale::disable_tailscale_serve(self.exec_runner.as_ref());
                (false, None, None)
            };
            let mut inner = self.inner.lock().unwrap();
            if let Some(r) = inner.running.as_mut() {
                r.tailscale_serve = ts_active;
                r.tailscale_url = ts_url;
                r.tailscale_active.store(ts_active, Ordering::SeqCst);
            }
            inner.last_error = ts_err;
            inner.config = PersistedWebServerConfig {
                enabled: true,
                port,
                tailscale_serve: ts_active,
            };
            save_persisted_config(&self.data_dir, &inner.config)?;
            return Ok(Self::status_from_inner(&mut inner));
        }

        // If restarting on a different port, wait for the old listener to drop and tear down stale Tailscale Serve if needed.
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
        let std_listener = std::net::TcpListener::bind(&bind_target).map_err(|err| {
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
        let ts_active_task = tailscale_active.clone();
        let exec_runner_task = self.exec_runner.clone();

        handle.spawn(async move {
            let stopped_by_daemon = Arc::new(AtomicBool::new(false));
            let stopped_by_daemon_sig = stopped_by_daemon.clone();
            {
                if let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) {
                    let _ = axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .with_graceful_shutdown(async move {
                        tokio::select! {
                            _ = shutdown_rx => {}
                            _ = server_stop_rx.changed() => {
                                stopped_by_daemon_sig.store(true, Ordering::SeqCst);
                            }
                        }
                    })
                    .await;
                }
                // `listener` is dropped here before signaling `done_tx`.
            }
            if stopped_by_daemon.load(Ordering::SeqCst)
                && ts_active_task.swap(false, Ordering::SeqCst)
            {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = tailscale::disable_tailscale_serve(exec_runner_task.as_ref());
                })
                .await;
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

        let mut inner = self.inner.lock().unwrap();
        inner.running = Some(RunningGateway {
            port: actual_port,
            bind_addr,
            url: local_url,
            tailscale_serve: ts_active,
            tailscale_url: ts_url,
            tailscale_active,
            shutdown_tx: Some(shutdown_tx),
            done_rx: Some(done_rx),
            exited,
        });
        inner.last_error = ts_err;
        inner.config = PersistedWebServerConfig {
            enabled: true,
            port: actual_port,
            tailscale_serve: ts_active,
        };
        save_persisted_config(&self.data_dir, &inner.config)?;
        Ok(Self::status_from_inner(&mut inner))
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
        let mut inner = self.inner.lock().unwrap();
        inner.last_error = None;
        inner.config.enabled = false;
        save_persisted_config(&self.data_dir, &inner.config)?;
        Ok(Self::status_from_inner(&mut inner))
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
