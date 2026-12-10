//! PTY viewer attachment — supports both zero-overhead in-process `LocalPtyBackend`
//! channels and generation-1 framed attachments over remote `canband` relays.
//! Closing a viewer never kills its PTY.
use super::*;
use std::{
    io::Read,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

pub enum Event {
    Data(Vec<u8>),
    Resize(u16, u16),
    Closed(Value),
    Lost(String),
}

/// Viewer display colors and cell metrics reported so display/cell-size queries
/// (`CSI 14 t`, `CSI 16 t`, OSC 10/11/12) are answered accurately.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayFacts {
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub cursor: Option<[u8; 3]>,
    pub cell: Option<(u32, u32)>,
}

impl DisplayFacts {
    fn hex(rgb: [u8; 3]) -> String {
        format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
    }

    pub fn to_json(&self) -> Value {
        json!({
            "fg": self.fg.map(Self::hex),
            "bg": self.bg.map(Self::hex),
            "cursor": self.cursor.map(Self::hex),
            "cell": self.cell.map(|(w, h)| [w.max(1), h.max(1)]),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.fg.is_none() && self.bg.is_none() && self.cursor.is_none() && self.cell.is_none()
    }
}

/// In-process input & resize sink implemented by `LocalPtyBackend`.
pub trait LocalPtyInput: Send + Sync {
    fn write_input(&self, data: &[u8]) -> Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> Result<()>;
    fn focus(&self, _on: bool) -> Result<()> {
        Ok(())
    }
    fn facts(&self, _display: &DisplayFacts) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) enum InputSink {
    Framed {
        writer: Arc<Mutex<Box<dyn Write + Send>>>,
        channel: u32,
        automatic_input: bool,
    },
    Local {
        sink: Arc<dyn LocalPtyInput>,
    },
}

/// A dedicated input writer lets human keystrokes bypass output receive waits.
#[derive(Clone)]
pub struct InputWriter {
    sink: InputSink,
}

impl InputWriter {
    pub fn input(&self, data: &[u8]) -> Result<()> {
        match &self.sink {
            InputSink::Framed {
                writer, channel, ..
            } => frame(&mut *writer.lock().unwrap(), *channel, 0, data),
            InputSink::Local { sink } => sink.write_input(data),
        }
    }

    pub fn automatic_input(&self, data: &[u8]) -> Result<()> {
        match &self.sink {
            InputSink::Framed {
                writer,
                channel,
                automatic_input,
            } => {
                let kind = if *automatic_input { 6 } else { 0 };
                frame(&mut *writer.lock().unwrap(), *channel, kind, data)
            }
            InputSink::Local { sink } => sink.write_input(data),
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        match &self.sink {
            InputSink::Framed {
                writer, channel, ..
            } => {
                let data = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
                frame(&mut *writer.lock().unwrap(), *channel, 3, &data)
            }
            InputSink::Local { sink } => sink.resize(cols, rows),
        }
    }

    pub fn focus(&self, on: bool) -> Result<()> {
        match &self.sink {
            InputSink::Framed {
                writer, channel, ..
            } => frame(&mut *writer.lock().unwrap(), *channel, 4, &[u8::from(on)]),
            InputSink::Local { sink } => sink.focus(on),
        }
    }

    pub fn facts(&self, display: &DisplayFacts) -> Result<()> {
        match &self.sink {
            InputSink::Framed {
                writer, channel, ..
            } => {
                let data = serde_json::to_vec(&display.to_json())?;
                frame(&mut *writer.lock().unwrap(), *channel, 5, &data)
            }
            InputSink::Local { sink } => sink.facts(display),
        }
    }
}

pub struct Attachment {
    viewer: Option<crate::activity::Viewer>,
    sink: InputSink,
    receiver: mpsc::Receiver<Event>,
    transport: Option<super::transport::Transport>,
    local_detach: Option<Arc<dyn Fn() + Send + Sync>>,
    aborted: AtomicBool,
    pub automatic_input: bool,
    pub prior_size: Option<(u16, u16)>,
    pub resized_on_attach: bool,
}

impl Attachment {
    /// Construct an in-process PTY attachment backed directly by `LocalPtyBackend`.
    pub fn from_local(
        sink: Arc<dyn LocalPtyInput>,
        receiver: mpsc::Receiver<Event>,
        detach: Arc<dyn Fn() + Send + Sync>,
        prior_size: Option<(u16, u16)>,
        resized_on_attach: bool,
    ) -> Self {
        Self {
            viewer: None,
            sink: InputSink::Local { sink },
            receiver,
            transport: None,
            local_detach: Some(detach),
            aborted: AtomicBool::new(false),
            automatic_input: true,
            prior_size,
            resized_on_attach,
        }
    }

    pub fn input_writer(&self) -> InputWriter {
        InputWriter {
            sink: self.sink.clone(),
        }
    }

    pub fn track_view(&mut self, core: &str, terminal: &str) {
        self.viewer = Some(crate::activity::Viewer::new(core, terminal));
    }

    pub fn recv(&self, timeout: Duration) -> Result<Option<Event>> {
        match self.receiver.recv_timeout(timeout) {
            Ok(v) => Ok(Some(v)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn input(&self, bytes: &[u8], automatic: bool) -> Result<()> {
        if !automatic && let Some(viewer) = &self.viewer {
            viewer.touch();
        }
        match &self.sink {
            InputSink::Framed {
                writer,
                channel,
                automatic_input,
            } => frame(
                &mut *writer.lock().unwrap(),
                *channel,
                if automatic && *automatic_input { 6 } else { 0 },
                bytes,
            ),
            InputSink::Local { sink } => sink.write_input(bytes),
        }
    }

    pub fn consumed(&self, len: usize) -> Result<()> {
        match &self.sink {
            InputSink::Framed {
                writer, channel, ..
            } => frame(
                &mut *writer.lock().unwrap(),
                *channel,
                1,
                &(len as u32).to_le_bytes(),
            ),
            InputSink::Local { .. } => Ok(()),
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.input_writer().resize(cols, rows)
    }

    pub fn focus(&self, on: bool) -> Result<()> {
        self.input_writer().focus(on)
    }

    pub fn facts(&self, display: &DisplayFacts) -> Result<()> {
        self.input_writer().facts(display)
    }

    /// Marks the attachment aborted and shuts down the transport / detaches viewer
    /// without blocking on `writer`.
    pub fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        if let Some(transport) = &self.transport {
            transport.shutdown();
        }
        if let Some(detach) = &self.local_detach {
            detach();
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if !self.aborted.load(Ordering::SeqCst) {
            match &self.sink {
                InputSink::Framed {
                    writer, channel, ..
                } => {
                    if let Ok(mut w) = writer.try_lock() {
                        let _ = frame(&mut *w, *channel, 2, &[]);
                    }
                }
                InputSink::Local { .. } => {}
            }
        }
        if let Some(detach) = self.local_detach.take() {
            detach();
        }
        // Dropping the transport closes only this viewer/relay, never its PTY.
        let _ = &self.transport;
    }
}

fn encode_frame(
    writer: &mut (impl Write + ?Sized),
    channel: u32,
    kind: u8,
    data: &[u8],
) -> Result<()> {
    ensure!(data.len() <= 16 * 1024 * 1024, "PTY frame too large");
    writer.write_all(&channel.to_le_bytes())?;
    writer.write_all(&[kind])?;
    writer.write_all(&(data.len() as u32).to_le_bytes())?;
    writer.write_all(data)?;
    Ok(())
}

fn frame(writer: &mut (impl Write + ?Sized), channel: u32, kind: u8, data: &[u8]) -> Result<()> {
    encode_frame(writer, channel, kind, data)?;
    writer.flush()?;
    Ok(())
}

fn read_frame(reader: &mut impl Read) -> Result<(u32, u8, Vec<u8>)> {
    let mut header = [0; 9];
    reader.read_exact(&mut header)?;
    let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
    ensure!(len <= 16 * 1024 * 1024, "Invalid PTY frame length");
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok((channel, header[4], body))
}

impl Client {
    pub fn attach(&self, terminal: &str, cols: u16, rows: u16) -> Result<Attachment> {
        self.attach_fenced(terminal, cols, rows, None)
    }

    pub fn attach_fenced(
        &self,
        terminal: &str,
        cols: u16,
        rows: u16,
        expected_core_id: Option<&str>,
    ) -> Result<Attachment> {
        self.attach_fenced_with_display(terminal, cols, rows, expected_core_id, None)
    }

    pub fn attach_fenced_with_display(
        &self,
        terminal: &str,
        cols: u16,
        rows: u16,
        expected_core_id: Option<&str>,
        display: Option<&DisplayFacts>,
    ) -> Result<Attachment> {
        // Local in-process attachment when no remote relay endpoint is configured.
        if self.config.relay_endpoint.is_none()
            && let Some(backend) = &self.backend
        {
            if let Some(expected) = expected_core_id {
                let status = backend.call("server.status", json!({}))?;
                let actual = status["core"]["id"].as_str().unwrap_or("");
                ensure!(
                    actual == expected,
                    "Core identity mismatch: expected {expected}, got {actual}"
                );
            }
            return backend.attach(terminal, cols, rows, display);
        }

        let mut transport =
            super::transport::connect_view_fenced(&self.config, Some(terminal), expected_core_id)?;
        let setup = (|| -> Result<_> {
            let mut stdin = transport.writer.take().unwrap();
            let mut reader = BufReader::new(transport.reader.take().unwrap());
            {
                let mut writer = BufWriter::new(&mut *stdin);
                write_json_line(
                    &mut writer,
                    &json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"generation":1,"framed":true,"features":["automatic_input"]}}),
                )?;
            }
            let line = read_bounded_json_line(&mut reader, MAX_JSON_FRAME_BYTES)?;
            let hello: Value = serde_json::from_str(&line)?;
            ensure!(hello.get("error").is_none(), "PTY handshake: {hello}");
            let supports_get = hello["result"]["methods"]
                .as_array()
                .is_some_and(|v| v.iter().any(|x| x == "terminal.get"));
            let history = if self.config.relay_endpoint.is_some() {
                400
            } else {
                2000
            };
            let mut attach_params =
                json!({"terminal": terminal, "cols": cols, "rows": rows, "history": history});
            if let Some(d) = display.filter(|d| !d.is_empty()) {
                attach_params["display"] = d.to_json();
            }
            let attach_id: u64 = if supports_get {
                let get_call = json!({"jsonrpc":"2.0","id":2,"method":"terminal.get","params":{"terminal":terminal}});
                let attach_call = json!({"jsonrpc":"2.0","id":3,"method":"terminal.attach","params":attach_params});
                let mut batch = Vec::new();
                encode_frame(&mut batch, 0, 0, &serde_json::to_vec(&get_call)?)?;
                encode_frame(&mut batch, 0, 0, &serde_json::to_vec(&attach_call)?)?;
                stdin.write_all(&batch)?;
                stdin.flush()?;
                3
            } else {
                let call = json!({"jsonrpc":"2.0","id":2,"method":"terminal.attach","params":attach_params});
                frame(&mut stdin, 0, 0, &serde_json::to_vec(&call)?)?;
                2
            };
            let mut prior_size: Option<(u16, u16)> = None;
            let result = loop {
                let (channel, kind, data) = read_frame(&mut reader)?;
                if channel == 0 && kind == 0 {
                    let value: Value = serde_json::from_slice(&data)?;
                    if supports_get && value["id"] == 2 {
                        if value.get("error").is_none()
                            && let (Some(c), Some(r)) = (
                                value["result"]["cols"]
                                    .as_u64()
                                    .and_then(|v| u16::try_from(v).ok()),
                                value["result"]["rows"]
                                    .as_u64()
                                    .and_then(|v| u16::try_from(v).ok()),
                            )
                            && c > 0
                            && r > 0
                        {
                            prior_size = Some((c, r));
                        }
                        continue;
                    }
                    if value["id"] == attach_id {
                        ensure!(value.get("error").is_none(), "PTY attach: {value}");
                        break value["result"].clone();
                    }
                }
            };
            let channel = u32::try_from(
                result["channel"]
                    .as_u64()
                    .context("PTY attach channel missing")?,
            )?;
            let auto = hello["result"]["features"]
                .as_array()
                .is_some_and(|v| v.iter().any(|x| x == "automatic_input"))
                && result["automatic_input"] == true;
            let resized_on_attach = prior_size.is_some_and(|(c, r)| c != cols || r != rows);
            Ok((stdin, reader, channel, auto, prior_size, resized_on_attach))
        })();
        let (stdin, mut reader, channel, automatic_input, prior_size, resized_on_attach) =
            match setup {
                Ok(v) => v,
                Err(e) => {
                    drop(transport);
                    return Err(e);
                }
            };
        let (tx, receiver) = mpsc::sync_channel(32);
        std::thread::spawn(move || {
            loop {
                match read_frame(&mut reader) {
                    Ok((c, kind, data)) if c == channel => {
                        let event = match kind {
                            0 => Event::Data(data),
                            2 => {
                                Event::Closed(serde_json::from_slice(&data).unwrap_or(Value::Null))
                            }
                            3 if data.len() == 4 => Event::Resize(
                                u16::from_le_bytes(data[..2].try_into().unwrap()),
                                u16::from_le_bytes(data[2..].try_into().unwrap()),
                            ),
                            _ => continue,
                        };
                        let closed = matches!(event, Event::Closed(_));
                        if tx.send(event).is_err() || closed {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = tx.send(Event::Lost(e.to_string()));
                        break;
                    }
                }
            }
        });
        Ok(Attachment {
            viewer: None,
            sink: InputSink::Framed {
                writer: Arc::new(Mutex::new(stdin)),
                channel,
                automatic_input,
            },
            receiver,
            transport: Some(transport),
            local_detach: None,
            aborted: AtomicBool::new(false),
            automatic_input,
            prior_size,
            resized_on_attach,
        })
    }
}

/// Forward a viewer's handshake and framed input; only human operations renew its lease.
pub fn relay_input(
    source: impl Read,
    mut writer: impl Write,
    target: Option<(String, String)>,
) -> Result<()> {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(source);
    let mut hello = Vec::new();
    reader.by_ref().take(65536).read_until(b'\n', &mut hello)?;
    ensure!(hello.last() == Some(&b'\n'), "Invalid viewer greeting");
    writer.write_all(&hello)?;
    writer.flush()?;
    loop {
        let mut header = [0; 9];
        if let Err(e) = reader.read_exact(&mut header) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(());
            }
            return Err(e.into());
        }
        let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
        let length = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
        ensure!(length <= 16 * 1024 * 1024, "Invalid viewer frame size");
        let mut data = vec![0; length];
        reader.read_exact(&mut data)?;
        if channel != 0
            && (header[4] == 0 && !data.is_empty() || header[4] == 4 && data == [1])
            && let Some((core, terminal)) = &target
        {
            crate::activity::touch(core, terminal);
        }
        writer.write_all(&header)?;
        writer.write_all(&data)?;
        writer.flush()?;
    }
}
