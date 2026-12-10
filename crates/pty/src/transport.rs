//! Byte transport for AppServer's remote terminal relay over Unix sockets,
//! authenticated TCP sockets, or registered multiplexed (`mux://`) bridges.
use super::*;
use std::{
    io::Read,
    net::{Shutdown, TcpStream, ToSocketAddrs},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, OnceLock},
};

pub type RelayOpener =
    Arc<dyn Fn(&str, Option<&str>, Option<&str>) -> Result<Transport> + Send + Sync>;

fn relay_opener_slot() -> &'static Mutex<Option<RelayOpener>> {
    static SLOT: OnceLock<Mutex<Option<RelayOpener>>> = OnceLock::new();
    SLOT.get_or_init(Default::default)
}

/// Registers an external relay opener (e.g. `mux://` over yamux) without coupling
/// `canban-pty` to async/multiplexing dependencies.
pub fn register_relay_opener(opener: RelayOpener) {
    *relay_opener_slot().lock().unwrap() = Some(opener);
}

enum RelaySocket {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl RelaySocket {
    fn shutdown(&self) {
        match self {
            Self::Unix(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
            Self::Tcp(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }
}

pub struct Transport {
    pub reader: Option<Box<dyn Read + Send>>,
    pub writer: Option<Box<dyn Write + Send>>,
    socket: Option<RelaySocket>,
}

impl Transport {
    pub fn from_unix_stream(socket: UnixStream) -> Result<Self> {
        Ok(Self {
            reader: Some(Box::new(socket.try_clone()?)),
            writer: Some(Box::new(socket.try_clone()?)),
            socket: Some(RelaySocket::Unix(socket)),
        })
    }

    /// Shuts down an underlying relay socket non-blockingly to unblock stuck readers/writers.
    pub fn shutdown(&self) {
        if let Some(socket) = &self.socket {
            socket.shutdown();
        }
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Some(socket) = &self.socket {
            socket.shutdown();
        }
    }
}

pub fn connect(config: &Config) -> Result<Transport> {
    connect_view_fenced(config, None, None)
}

pub fn connect_view(config: &Config, terminal: Option<&str>) -> Result<Transport> {
    connect_view_fenced(config, terminal, None)
}

pub fn handshake_relay<S: Read + Write>(
    socket: &mut S,
    terminal: Option<&str>,
    expected_core_id: Option<&str>,
    auth_token: Option<&str>,
) -> Result<()> {
    let mut params = json!({"terminal": terminal});
    if let Some(core_id) = expected_core_id {
        params["expected_core_id"] = json!(core_id);
    }
    let mut req = json!({"jsonrpc": "2.0", "id": 0, "method": "herdr.connect", "params": params});
    if let Some(token) = auth_token.filter(|t| !t.is_empty()) {
        req["auth"] = json!(token);
    }
    {
        let mut writer = BufWriter::new(&mut *socket);
        write_json_line(&mut writer, &req)?;
    }
    // Consume precisely one line; no buffered reader may eat stream bytes.
    let mut bytes = Vec::new();
    let mut byte = [0];
    let mut saw_newline = false;
    while socket.read(&mut byte)? == 1 {
        if byte[0] == b'\n' {
            saw_newline = true;
            break;
        }
        bytes.push(byte[0]);
        ensure!(bytes.len() < 65536, "Invalid relay greeting");
    }
    if !saw_newline {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "Relay closed before completing greeting",
        )
        .into());
    }
    let reply: Value = serde_json::from_slice(&bytes)?;
    if let Some(err) = reply.get("error") {
        anyhow::bail!(
            "Relay error: {}",
            err["message"].as_str().unwrap_or("unavailable")
        );
    }
    ensure!(reply["result"]["ready"] == true, "Relay failed: {reply}");
    Ok(())
}

pub fn connect_view_fenced(
    config: &Config,
    terminal: Option<&str>,
    expected_core_id: Option<&str>,
) -> Result<Transport> {
    let Some(endpoint) = &config.relay_endpoint else {
        anyhow::bail!(
            "No relay_endpoint configured; local PTYs attach directly via LocalPtyBackend"
        );
    };
    if endpoint.starts_with("mux://") {
        let opener = relay_opener_slot()
            .lock()
            .unwrap()
            .clone()
            .context("Multiplexed relay opener is not registered")?;
        return opener(endpoint, terminal, expected_core_id);
    }
    if let Some(addr_str) = endpoint.strip_prefix("tcp://") {
        let sock_addr = addr_str
            .to_socket_addrs()
            .with_context(|| format!("Invalid TCP relay address {addr_str}"))?
            .next()
            .with_context(|| format!("Could not resolve TCP relay address {addr_str}"))?;
        let mut socket = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(10))
            .with_context(|| format!("AppServer TCP Terminal relay unavailable at {addr_str}"))?;
        let _ = socket.set_nodelay(true);
        socket.set_read_timeout(Some(Duration::from_secs(90)))?;
        socket.set_write_timeout(Some(Duration::from_secs(90)))?;
        handshake_relay(
            &mut socket,
            terminal,
            expected_core_id,
            config.relay_token.as_deref(),
        )?;
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(Some(Duration::from_secs(10)))?;
        return Ok(Transport {
            reader: Some(Box::new(socket.try_clone()?)),
            writer: Some(Box::new(socket.try_clone()?)),
            socket: Some(RelaySocket::Tcp(socket)),
        });
    }
    let mut socket =
        UnixStream::connect(endpoint).context("AppServer Terminal relay unavailable")?;
    socket.set_read_timeout(Some(Duration::from_secs(90)))?;
    handshake_relay(
        &mut socket,
        terminal,
        expected_core_id,
        config.relay_token.as_deref(),
    )?;
    socket.set_read_timeout(None)?;
    let _ = socket.set_write_timeout(Some(Duration::from_secs(10)));
    Ok(Transport {
        reader: Some(Box::new(socket.try_clone()?)),
        writer: Some(Box::new(socket.try_clone()?)),
        socket: Some(RelaySocket::Unix(socket)),
    })
}
