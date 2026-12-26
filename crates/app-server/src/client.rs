//! UI-side access to authoritative Canban services over local Unix sockets,
//! authenticated Tailscale/TCP sockets, or SSH-forwarded Unix sockets.
use super::*;
use canban_client::push::change_topic;
pub use canban_transport::ClientEndpoint;

#[cfg(test)]
pub(crate) fn rpc_tcp(
    addr: &str,
    server_pubkey: Option<&str>,
    auth: canban_transport::TcpAuthMode,
    client_keypair: Arc<canban_transport::NoiseKeypair>,
    method: &str,
    params: Value,
) -> Result<Value> {
    let _rpc = canban_profiler::Span::new("rpc.request");
    canban_client::rpc_tcp_once(addr, server_pubkey, auth, client_keypair, method, params)
}

pub struct AppClient {
    pub home: PathBuf,
    transport: Arc<canban_transport::ClientTransport>,
    cli: PathBuf,
    explicit_endpoint: bool,
    server_id: Option<String>,
    respawn_lock: Mutex<()>,
    config: RwLock<Config>,
    server_notice: Option<String>,
}

pub(crate) fn init_mux_relay_opener() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        canban_pty::transport::register_relay_opener(Arc::new(
            |endpoint, terminal, expected_core_id| {
                let key = endpoint
                    .strip_prefix("mux://")
                    .context("Invalid mux relay endpoint")?;
                if key.starts_with("offline:") {
                    bail!("Remote host is offline");
                }
                let mut app_side = canban_transport::open_mux_bridge(key)?;
                let _ = app_side.set_read_timeout(Some(Duration::from_secs(90)));
                let _ = app_side.set_write_timeout(Some(Duration::from_secs(90)));
                canban_pty::transport::handshake_relay(
                    &mut app_side,
                    terminal,
                    expected_core_id,
                    None,
                )?;
                let _ = app_side.set_read_timeout(None);
                let _ = app_side.set_write_timeout(Some(Duration::from_secs(10)));
                canban_pty::transport::Transport::from_unix_stream(app_side)
            },
        ));
    });
}

#[derive(Clone, Debug)]
pub enum ClientPushEvent {
    State(AppEvent),
    UpdateChanged(Value),
    UtilitiesChanged(Value),
    UsageChanged(Value),
    HerdrInstall(Value),
    ChatDelta {
        seq: u64,
        thread_id: String,
        patch: Option<Value>,
        message: Option<Value>,
    },
    OrchestrationDelta {
        seq: u64,
        thread_id: String,
        swarm_id: Option<String>,
        run_id: Option<String>,
        board_head_seq: Option<u64>,
    },
    WebSessionRevoked {
        seq: u64,
        session_id: String,
    },
}

#[derive(Debug, Clone)]
pub struct BackendOlder {
    pub home: PathBuf,
    pub ping: Value,
    pub explicit_endpoint: bool,
}
impl std::fmt::Display for BackendOlder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The backend is older than this App (backend API {}, App API {API_VERSION}). Update the backend using the installed App.",
            self.ping["api_version"]
        )
    }
}
impl std::error::Error for BackendOlder {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectProgress {
    pub phase: String,
    pub tag: String,
    pub detail: String,
}

impl AppClient {
    pub fn connect_or_start(home: PathBuf, cli: &Path) -> Result<Arc<Self>> {
        Self::connect_or_start_inner(home, cli, None, true, |_| {})
    }

    pub fn connect_or_start_ui(home: PathBuf, cli: &Path, ui_pid: u32) -> Result<Arc<Self>> {
        Self::connect_or_start_inner(home, cli, Some(ui_pid), true, |_| {})
    }

    pub fn connect_or_start_ui_with_progress(
        home: PathBuf,
        cli: &Path,
        ui_pid: u32,
        on_progress: impl FnMut(ConnectProgress),
    ) -> Result<Arc<Self>> {
        Self::connect_or_start_inner(home, cli, Some(ui_pid), true, on_progress)
    }

    /// Connect directly to an explicit `home`'s Unix socket (`home/app.sock`) without
    /// consulting `CANBAN_ENDPOINT` in the process environment.
    pub fn connect_home(home: PathBuf, cli: &Path) -> Result<Arc<Self>> {
        Self::connect_or_start_inner(home, cli, None, false, |_| {})
    }

    /// Connect to a remote Noise_XX E2EE TCP `canband` daemon without spawning a local daemon.
    pub fn connect_tcp(
        addr: String,
        server_pubkey: Option<String>,
        auth: canban_transport::TcpAuthMode,
        client_keypair: Arc<canban_transport::NoiseKeypair>,
    ) -> Result<Arc<Self>> {
        init_mux_relay_opener();
        let transport = Arc::new(canban_transport::ClientTransport::connect_tcp(
            addr,
            server_pubkey,
            auth,
            network::hostname_string(),
            client_keypair,
        )?);
        Self::connect_remote_transport(transport)
    }

    /// Connect to a remote `canband` exposed via a local SSH-forwarded Unix socket.
    pub fn connect_ssh_socket(socket_path: PathBuf) -> Result<Arc<Self>> {
        let transport = Arc::new(canban_transport::ClientTransport::connect_unix(
            socket_path,
        )?);
        Self::connect_remote_transport(transport)
    }

    fn connect_remote_transport(
        transport: Arc<canban_transport::ClientTransport>,
    ) -> Result<Arc<Self>> {
        let ping = transport
            .call("app.ping", &json!({}))
            .inspect_err(|_| transport.close())?;
        let mut server_notice = None;
        match canban_updater::backend_order(&ping, &canban_updater::Build::current()) {
            std::cmp::Ordering::Less => {
                transport.close();
                return Err(BackendOlder {
                    home: PathBuf::from(ping["home"].as_str().unwrap_or_default()),
                    ping,
                    explicit_endpoint: true,
                }
                .into());
            }
            std::cmp::Ordering::Greater => {
                server_notice =
                    Some("The remote backend is newer than this App. Please update Canban.".into());
            }
            std::cmp::Ordering::Equal => {}
        }
        let state = transport
            .call("app.state", &json!({}))
            .inspect_err(|_| transport.close())?;
        let server_id = state["server_id"]
            .as_str()
            .or_else(|| ping["server_id"].as_str())
            .map(str::to_owned);
        Ok(Arc::new(Self {
            home: PathBuf::from(strp(&state, "home")?),
            transport,
            cli: PathBuf::new(),
            explicit_endpoint: true,
            server_id,
            respawn_lock: Mutex::new(()),
            config: RwLock::new(serde_json::from_value(state["config"].clone())?),
            server_notice,
        }))
    }

    fn connect_or_start_inner(
        home: PathBuf,
        cli: &Path,
        ui_pid: Option<u32>,
        honor_env_endpoint: bool,
        mut on_progress: impl FnMut(ConnectProgress),
    ) -> Result<Arc<Self>> {
        let mut emit = |phase: &str, tag: &str, detail: String| {
            on_progress(ConnectProgress {
                phase: phase.to_owned(),
                tag: tag.to_owned(),
                detail,
            });
        };
        let explicit = honor_env_endpoint
            .then(|| std::env::var_os("CANBAN_ENDPOINT"))
            .flatten();
        if let Some(raw_os) = &explicit {
            let raw_str = raw_os.to_string_lossy();
            if let ClientEndpoint::Tcp {
                addr,
                server_pubkey,
                auth,
            } = canban_client::parse_endpoint(&raw_str)
            {
                emit("connect", "REMOTE", format!("Connecting to {addr}…"));
                let kp = canban_client::load_cli_client_keypair(Some(&home))?;
                return Self::connect_tcp(addr, server_pubkey, auth, kp);
            }
        }
        let sock_path = explicit
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("app.sock"));
        if explicit.is_none()
            && !canban_updater::handoff::authorized(&home)
            && canban_updater::handoff::active(&home)
        {
            emit(
                "handoff",
                "HANDOFF",
                "Resuming pending backend upgrade handoff…".into(),
            );
            let updater = cli.with_file_name("canban-updater");
            let replaces_ui = canban_updater::handoff::resume_with(
                &home,
                updater.is_file().then_some(updater.as_path()),
                ui_pid,
            )?;
            let until = std::time::Instant::now() + Duration::from_secs(100);
            let mut last_handoff_phase = String::new();
            while canban_updater::handoff::active(&home) {
                let journal = canban_updater::handoff::journal(&home)?;
                ensure!(
                    journal.phase != "manual_recovery",
                    "Upgrade recovery failed; inspect updates/updater.log"
                );
                if journal.phase != last_handoff_phase && !journal.phase.is_empty() {
                    last_handoff_phase = journal.phase.clone();
                    emit(
                        "handoff",
                        "HANDOFF",
                        format!("Upgrade handoff phase: {}", journal.phase),
                    );
                }
                ensure!(
                    std::time::Instant::now() < until,
                    "Upgrade/recovery is still in progress"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            if replaces_ui && ui_pid.is_some() {
                std::thread::sleep(Duration::from_secs(5));
            }
        }
        if rpc(&sock_path, "app.ping", json!({})).is_err() && explicit.is_none() {
            emit(
                "spawn",
                "DAEMON",
                "app.sock offline → spawning `canban serve`".into(),
            );
            Self::spawn_daemon(&home, cli)?;
        }
        let mut state = None;
        let mut server_notice = None;
        let mut last_error: Option<anyhow::Error> = None;
        let mut server_id = None;
        let mut last_daemon_progress: Option<(String, String)> = None;
        for _ in 0..100 {
            let ping_started = std::time::Instant::now();
            match rpc(&sock_path, "app.ping", json!({})) {
                Ok(ping) => {
                    let ping_ms = ping_started.elapsed().as_millis();
                    let api_ver = ping["api_version"].as_u64().unwrap_or(API_VERSION as u64);
                    emit(
                        "rpc",
                        "RPC",
                        format!("app.ping OK (API v{api_ver}, {ping_ms}ms)"),
                    );
                    server_id = ping["server_id"].as_str().map(str::to_owned);
                    match canban_updater::backend_order(&ping, &canban_updater::Build::current()) {
                        std::cmp::Ordering::Less => {
                            return Err(BackendOlder {
                                home,
                                ping,
                                explicit_endpoint: explicit.is_some(),
                            }
                            .into());
                        }
                        std::cmp::Ordering::Greater => server_notice = Some(
                            "The backend is newer than this App. Please use a newer Canban App."
                                .into(),
                        ),
                        std::cmp::Ordering::Equal => {}
                    }
                    match rpc(&sock_path, "app.state", json!({})) {
                        Ok(v) => {
                            if server_id.is_none() {
                                server_id = v["server_id"].as_str().map(str::to_owned);
                            }
                            state = Some(v);
                            break;
                        }
                        Err(err) => {
                            if err.downcast_ref::<std::io::Error>().is_some() {
                                last_error = Some(err);
                            } else {
                                // `app.ping` succeeded, so an application-level JSON-RPC error
                                // from `app.state` is deterministic—surface the root cause immediately.
                                return Err(err.context("AppServer failed to load state"));
                            }
                        }
                    }
                }
                Err(err) => {
                    last_error = Some(err);
                    if explicit.is_none()
                        && let Some(prog) = crate::startup_progress::read_startup_progress(&home)
                    {
                        let key = (prog.phase.clone(), prog.detail.clone());
                        if last_daemon_progress.as_ref() != Some(&key) {
                            emit(&prog.phase, &prog.tag, prog.detail);
                            last_daemon_progress = Some(key);
                        }
                    }
                }
            }
            if explicit.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let state = match state {
            Some(v) => v,
            None => {
                let detail = last_error.map(|e| format!(": {e:#}")).unwrap_or_default();
                bail!("AppServer unavailable; inspect server.log or CANBAN_ENDPOINT{detail}");
            }
        };
        Ok(Arc::new(Self {
            home: PathBuf::from(strp(&state, "home")?),
            transport: Arc::new(canban_transport::ClientTransport::unix(sock_path)),
            cli: cli.to_path_buf(),
            explicit_endpoint: explicit.is_some(),
            server_id,
            respawn_lock: Mutex::new(()),
            config: RwLock::new(serde_json::from_value(state["config"].clone())?),
            server_notice,
        }))
    }

    fn daemon_command(home: &Path, cli: &Path) -> std::process::Command {
        let mut cmd = canban_exec::raw_command(cli);
        cmd.arg("--home").arg(home).arg("serve");
        canban_exec::strip_herdr_terminal_scope_env(&mut cmd);
        cmd.env_remove("CANBAN_ENDPOINT")
            .env_remove("CANBAN_CARD")
            .env_remove("CARD_ID")
            .env_remove("CANBAN_PROJECT")
            .env_remove("CANBAN_PROFILE_ID")
            .env_remove("CANBAN_SESSION_ID")
            .env_remove("CANBAN_RUN_DIR");
        cmd
    }

    fn spawn_daemon(home: &Path, cli: &Path) -> Result<()> {
        std::fs::create_dir_all(home)?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(home.join("server.log"))?;
        use std::os::unix::process::CommandExt;
        // Separate process group, lifetime owned by the service, not its UI.
        Self::daemon_command(home, cli)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .spawn()?;
        Ok(())
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let _rpc = canban_profiler::Span::new("rpc.request");
        let value = match self.transport.call(method, &params) {
            Ok(v) => v,
            Err(first_err) => {
                let ClientEndpoint::Unix(sock_path) = self.transport.endpoint() else {
                    return Err(first_err);
                };
                if self.transport.is_mux() {
                    return Err(first_err);
                }
                let connect_failed = first_err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| {
                        matches!(
                            io.kind(),
                            std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::NotFound
                                | std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::ConnectionReset
                        )
                    });
                if !connect_failed
                    || self.explicit_endpoint
                    || !self.cli.exists()
                    || instance::read_executable(&self.cli)
                        .ok()
                        .flatten()
                        .is_some()
                    || canban_updater::handoff::active(&self.home)
                {
                    return Err(first_err);
                }
                let _guard = self.respawn_lock.lock().unwrap();
                self.transport.clear_pool();
                if rpc(sock_path, "app.ping", json!({})).is_err()
                    && !canban_updater::handoff::active(&self.home)
                {
                    let _ = Self::spawn_daemon(&self.home, &self.cli);
                    for _ in 0..50 {
                        if rpc(sock_path, "app.ping", json!({})).is_ok() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                self.transport.call(method, &params)?
            }
        };
        self.cache_config_reply(method, &value);
        Ok(value)
    }

    fn cache_config_reply(&self, method: &str, value: &Value) {
        match method {
            "config.agents.save" | "agent.setup" => {
                if let Ok(cfg) = serde_json::from_value::<Config>(value.clone()) {
                    self.set_cached_config(cfg);
                }
            }
            "scheduler.configure" => {
                if let Ok(settings) = serde_json::from_value::<SchedulerSettings>(value.clone()) {
                    self.config.write().unwrap().scheduler = settings;
                }
            }
            _ => {}
        }
    }

    pub fn ping_with_rtt(&self) -> Result<(Value, u64)> {
        let started = std::time::Instant::now();
        let ping = self.call("app.ping", json!({}))?;
        let rtt_ms = started.elapsed().as_millis() as u64;
        Ok((ping, rtt_ms))
    }

    pub fn server_id(&self) -> Option<&str> {
        self.server_id.as_deref()
    }

    pub fn endpoint(&self) -> &ClientEndpoint {
        self.transport.endpoint()
    }

    pub(crate) fn transport(&self) -> &Arc<canban_transport::ClientTransport> {
        &self.transport
    }

    pub fn is_remote(&self) -> bool {
        self.explicit_endpoint
    }

    pub fn server_notice(&self) -> Option<&str> {
        self.server_notice.as_deref()
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let mut state = self.call("app.state", json!({}))?;
        *self.config.write().unwrap() = serde_json::from_value(state["config"].take())?;
        Ok(serde_json::from_value(state["snapshot"].take())?)
    }

    pub fn runtime_state(&self) -> Result<RuntimeState> {
        let mut state = self.call("runtime.state", json!({}))?;
        Ok(serde_json::from_value(state["runtime"].take())?)
    }

    pub(crate) fn set_cached_config(&self, cfg: Config) {
        *self.config.write().unwrap() = cfg;
    }

    pub fn config(&self) -> Config {
        let mut c = self.config.read().unwrap().clone();
        c.relay_endpoint = Some(self.transport.relay_endpoint());
        c.relay_token = None;
        c
    }

    pub fn subscribe(self: &Arc<Self>) -> mpsc::Receiver<AppEvent> {
        let (tx, rx) = mpsc::channel();
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            run_subscribe_worker(
                &weak,
                &["snapshot"],
                || false,
                || {},
                |ev| match ev {
                    ClientPushEvent::State(app_ev) => tx.send(app_ev).is_ok(),
                    _ => true,
                },
            );
        });
        rx
    }

    pub fn subscribe_topics(
        self: &Arc<Self>,
        topics: &'static [&'static str],
    ) -> tokio::sync::mpsc::UnboundedReceiver<ClientPushEvent> {
        self.subscribe_mapped(topics, |ev| ev)
    }

    #[cfg(test)]
    pub(crate) fn subscribe_topics_ready(
        self: &Arc<Self>,
        topics: &'static [&'static str],
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<ClientPushEvent>,
        mpsc::Receiver<()>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            run_subscribe_worker(
                &weak,
                topics,
                || tx.is_closed(),
                || {
                    let _ = ready_tx.send(());
                },
                |ev| tx.send(ev).is_ok(),
            );
        });
        (rx, ready_rx)
    }

    pub fn subscribe_mapped<T: Send + 'static>(
        self: &Arc<Self>,
        topics: &'static [&'static str],
        mut map: impl FnMut(ClientPushEvent) -> T + Send + 'static,
    ) -> tokio::sync::mpsc::UnboundedReceiver<T> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            run_subscribe_worker(
                &weak,
                topics,
                || tx.is_closed(),
                || {},
                |ev| tx.send(map(ev)).is_ok(),
            );
        });
        rx
    }
}

fn run_subscribe_worker(
    weak: &std::sync::Weak<AppClient>,
    topics: &[&str],
    is_closed: impl Fn() -> bool,
    on_ready: impl FnMut(),
    emit: impl FnMut(ClientPushEvent) -> bool,
) {
    let mut subscriber = PushSubscriber {
        weak,
        topics,
        last: Value::Null,
        connected: false,
        is_closed,
        on_ready,
        emit,
    };
    subscriber.run();
}

struct PushSubscriber<'a, FClosed, FReady, FEmit> {
    weak: &'a std::sync::Weak<AppClient>,
    topics: &'a [&'a str],
    last: Value,
    connected: bool,
    is_closed: FClosed,
    on_ready: FReady,
    emit: FEmit,
}

impl<FClosed, FReady, FEmit> PushSubscriber<'_, FClosed, FReady, FEmit>
where
    FClosed: Fn() -> bool,
    FReady: FnMut(),
    FEmit: FnMut(ClientPushEvent) -> bool,
{
    fn run(&mut self) {
        while !(self.is_closed)() {
            let Some(app) = self.weak.upgrade() else {
                break;
            };
            let transport = app.transport.clone();
            drop(app);
            match self.run_session(&transport) {
                Ok(true) => return,
                Ok(false) | Err(_) => {
                    if (self.is_closed)() {
                        return;
                    }
                    self.connected = false;
                    std::thread::sleep(Duration::from_millis(750));
                }
            }
        }
    }

    fn run_session(&mut self, transport: &canban_transport::ClientTransport) -> Result<bool> {
        let stream = transport
            .open_sync_stream(Some(Duration::from_secs(45)), Some(Duration::from_secs(30)))?;
        let (read_io, mut write_io) = (stream.reader, stream.writer);
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "app.subscribe",
            "params": {
                "after": self.last["revision"],
                "topics": self.topics,
            }
        });
        canban_transport::write_json_line(&mut write_io, &req)?;

        let mut reader = BufReader::new(read_io);
        let Some(line) = canban_transport::read_bounded_line_sync(
            &mut reader,
            canban_transport::MAX_FRAME_BYTES,
        )?
        else {
            return Ok(false);
        };
        let reply: Value = serde_json::from_str(&line)?;
        if let Some(err) = reply.get("error") {
            let msg = err["message"].as_str().unwrap_or("app.subscribe failed");
            bail!("{msg}");
        }
        let result = reply
            .get("result")
            .context("Invalid app.subscribe response")?;
        let want_snapshot = self.topics.is_empty() || self.topics.contains(&"snapshot");
        if want_snapshot && (!self.connected || result["changed"] == true) {
            if !(self.emit)(ClientPushEvent::State(AppEvent::Changed {
                topic: change_topic(self.connected, &self.last, result),
                card_id: None,
            })) {
                return Ok(true);
            }
            self.last = super::state::state_marker(result);
        }
        self.connected = true;
        (self.on_ready)();

        loop {
            let Some(line) = canban_transport::read_bounded_line_sync(
                &mut reader,
                canban_transport::MAX_FRAME_BYTES,
            )?
            else {
                return Ok(false);
            };
            if self.weak.strong_count() == 0 || (self.is_closed)() {
                return Ok(true);
            }
            let mut msg: Value = serde_json::from_str(&line)?;
            let push_ev = match msg["method"].as_str() {
                Some("heartbeat") => continue,
                Some("event") => {
                    let params = &msg["params"];
                    let topic = static_event_topic(params["topic"].as_str(), &self.last, params);
                    let card_id = params["card_id"].as_str().map(str::to_owned);
                    self.last = super::state::state_marker(params);
                    ClientPushEvent::State(AppEvent::Changed { topic, card_id })
                }
                Some("update.changed") => {
                    ClientPushEvent::UpdateChanged(msg["params"]["state"].take())
                }
                Some("utilities.changed") => {
                    ClientPushEvent::UtilitiesChanged(msg["params"]["state"].take())
                }
                Some("usage.changed") => {
                    ClientPushEvent::UsageChanged(msg["params"]["state"].take())
                }
                Some("herdr.install") => {
                    ClientPushEvent::HerdrInstall(msg["params"]["state"].take())
                }
                Some("chat.delta") => {
                    let patch = match msg["params"]["patch"].take() {
                        Value::Null => None,
                        v => Some(v),
                    };
                    let message = match msg["params"]["message"].take() {
                        Value::Null => None,
                        v => Some(v),
                    };
                    ClientPushEvent::ChatDelta {
                        seq: msg["params"]["seq"].as_u64().unwrap_or(0),
                        thread_id: msg["params"]["thread_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        patch,
                        message,
                    }
                }
                Some("orchestration.delta") => ClientPushEvent::OrchestrationDelta {
                    seq: msg["params"]["seq"].as_u64().unwrap_or(0),
                    thread_id: msg["params"]["thread_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    swarm_id: msg["params"]["swarm_id"].as_str().map(str::to_owned),
                    run_id: msg["params"]["run_id"].as_str().map(str::to_owned),
                    board_head_seq: msg["params"]["board_head_seq"].as_u64(),
                },
                Some("web.session.revoked") => ClientPushEvent::WebSessionRevoked {
                    seq: msg["params"]["seq"].as_u64().unwrap_or(0),
                    session_id: msg["params"]["session_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                },
                _ => continue,
            };
            if !(self.emit)(push_ev) {
                return Ok(true);
            }
        }
    }
}

impl AppClient {
    /// Maps a raw push event `topic` string to its canonical static topic using the same
    /// fallback rules as live push subscriptions.
    pub fn map_push_event_topic(
        raw: Option<&str>,
        previous: &Value,
        params: &Value,
    ) -> &'static str {
        static_event_topic(raw, previous, params)
    }
}

fn static_event_topic(raw: Option<&str>, previous: &Value, params: &Value) -> &'static str {
    match raw {
        Some("resync") => "resync",
        Some("github") => "github",
        Some("review") => "review",
        Some("configuration") => "configuration",
        Some("desktop") => "desktop",
        Some("schedules") => "schedules",
        Some("terminals") => "terminals",
        Some("reclaim") => "reclaim",
        Some("runtime") => "runtime",
        Some("worktrees") => "worktrees",
        Some("execution") => "execution",
        Some("host") => "host",
        Some("bot_commands") => "bot_commands",
        Some("acp_runtimes") => "acp_runtimes",
        Some("chat") => "chat",
        Some("application") => "application",
        _ => change_topic(true, previous, params),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_service_order_uses_api_not_cargo_package_version() {
        let app = canban_updater::Build::current();
        assert!(
            canban_updater::backend_order(&json!({"version":env!("CARGO_PKG_VERSION")}), &app)
                .is_lt()
        );
        assert!(canban_updater::backend_order(&json!({"api_version":API_VERSION-1}), &app).is_lt());
        assert!(canban_updater::backend_order(&json!({"api_version":API_VERSION}), &app).is_eq());
        assert!(canban_updater::backend_order(&json!({"api_version":API_VERSION+1}), &app).is_gt());
    }
    #[test]
    fn spawn_daemon_command_strips_herdr_terminal_scope_and_context_env() {
        let cmd = AppClient::daemon_command(Path::new("/tmp/canban-home"), Path::new("canban"));
        let envs: std::collections::BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in [
            "HC_SCOPE",
            "HC_TERMINAL_ID",
            "HC_TERMINAL_SOCKET",
            "CANBAN_ENDPOINT",
            "CANBAN_CARD",
            "CARD_ID",
            "CANBAN_PROJECT",
            "CANBAN_PROFILE_ID",
            "CANBAN_SESSION_ID",
            "CANBAN_RUN_DIR",
        ] {
            assert_eq!(envs.get(key), Some(&None), "{key} must be removed");
        }
        assert!(!envs.contains_key("HC_SESSION"));
        assert!(!envs.contains_key("HC_SOCKET"));
    }
}
