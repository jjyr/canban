//! Shared newline-delimited JSON (JSONL) stdio transport for ACP-compatible sessions.
//!
//! Owns the generic `AsyncRead`/`AsyncWrite` framing engine, outbound writer task,
//! EOF trailing-line flush, guaranteed `AcpEvent::Closed` emission, and abort-on-drop
//! task lifecycle shared by [`crate::AcpStdioClient`], [`crate::CodexAppServerSession`],
//! and [`crate::PiRpcSession`].

use std::{future::Future, marker::PhantomData};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc},
    task::JoinHandle,
};

use crate::protocol::AcpEvent;

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const READ_CHUNK_SIZE: usize = 8192;

/// Why the JSONL reader loop terminated.
pub(crate) enum ReadClose {
    /// Clean EOF (`reader.read` returned `Ok(0)`).
    Eof,
    /// Underlying I/O error while reading from the stream.
    Error(std::io::Error),
}

/// Which writer I/O step failed.
pub(crate) enum WriteOp {
    Write,
    Flush,
}

/// Protocol-specific line decoder and teardown hook for [`JsonlStdioTransport`]'s reader task.
pub(crate) trait JsonlReaderHandler: Send + 'static {
    /// Handles a single LF-delimited, non-empty raw frame (with trailing `\n` and optional `\r`
    /// already stripped).
    fn on_line(
        &mut self,
        line: &[u8],
        outbound_tx: &mpsc::Sender<Vec<u8>>,
        event_tx: &mpsc::Sender<AcpEvent>,
    ) -> impl Future<Output = ()> + Send;

    /// Called once when the reader loop exits (after any trailing unterminated bytes at EOF have
    /// been dispatched to [`Self::on_line`]). Implementations fail pending requests/turns and
    /// return the optional reason emitted in [`AcpEvent::Closed`].
    fn on_close(&mut self, close: ReadClose) -> impl Future<Output = Option<String>> + Send;
}

/// Protocol-specific hooks for [`JsonlStdioTransport`]'s writer task.
pub(crate) trait JsonlWriterHandler: Send + 'static {
    /// Called when `write_all` or `flush` fails, right before the writer task exits.
    fn on_write_error(
        &mut self,
        op: WriteOp,
        err: std::io::Error,
    ) -> impl Future<Output = ()> + Send;

    /// Called synchronously after a frame has been written and flushed to the underlying writer.
    fn on_flushed(&mut self, _frame: &[u8]) {}

    /// Called when the outbound channel closes cleanly without a write error.
    fn on_shutdown(&mut self) {}
}

/// Deep JSONL stdio transport owning the reader/writer tasks, channels, and abort-on-drop cleanup.
pub(crate) struct JsonlStdioTransport<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    outbound_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<AcpEvent>,
    event_rx: Mutex<mpsc::Receiver<AcpEvent>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
    _io: PhantomData<fn() -> (R, W)>,
}

impl<R, W> Drop for JsonlStdioTransport<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

impl<R, W> JsonlStdioTransport<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    pub(crate) fn spawn<RH, WH>(
        reader: R,
        writer: W,
        reader_handler: RH,
        writer_handler: WH,
    ) -> Self
    where
        RH: JsonlReaderHandler,
        WH: JsonlWriterHandler,
    {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel::<AcpEvent>(EVENT_CHANNEL_CAPACITY);

        let writer_task = tokio::spawn(run_writer(writer, outbound_rx, writer_handler));
        let reader_task = tokio::spawn(run_reader(
            reader,
            outbound_tx.clone(),
            event_tx.clone(),
            reader_handler,
        ));

        Self {
            outbound_tx,
            event_tx,
            event_rx: Mutex::new(event_rx),
            reader_task,
            writer_task,
            _io: PhantomData,
        }
    }

    pub(crate) fn outbound_tx(&self) -> &mpsc::Sender<Vec<u8>> {
        &self.outbound_tx
    }

    pub(crate) fn event_tx(&self) -> &mpsc::Sender<AcpEvent> {
        &self.event_tx
    }

    pub(crate) async fn next_event(&self) -> Option<AcpEvent> {
        let mut rx = self.event_rx.lock().await;
        rx.recv().await
    }

    pub(crate) fn try_next_event(&self) -> Option<AcpEvent> {
        let mut rx = self.event_rx.try_lock().ok()?;
        rx.try_recv().ok()
    }
}

async fn run_writer<W, H>(mut writer: W, mut outbound_rx: mpsc::Receiver<Vec<u8>>, mut handler: H)
where
    W: AsyncWrite + Unpin + Send + 'static,
    H: JsonlWriterHandler,
{
    while let Some(frame) = outbound_rx.recv().await {
        if let Err(err) = writer.write_all(&frame).await {
            handler.on_write_error(WriteOp::Write, err).await;
            return;
        }
        if let Err(err) = writer.flush().await {
            handler.on_write_error(WriteOp::Flush, err).await;
            return;
        }
        handler.on_flushed(&frame);
    }
    handler.on_shutdown();
}

async fn run_reader<R, H>(
    mut reader: R,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<AcpEvent>,
    mut handler: H,
) where
    R: AsyncRead + Unpin + Send + 'static,
    H: JsonlReaderHandler,
{
    let mut line_buf: Vec<u8> = Vec::with_capacity(READ_CHUNK_SIZE);
    let mut chunk = [0u8; READ_CHUNK_SIZE];

    let close = loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                // Flush any trailing unterminated line before closing so the final frame
                // is never silently dropped at EOF.
                if !line_buf.is_empty() {
                    let mut trailing = std::mem::take(&mut line_buf);
                    if trailing.last() == Some(&b'\r') {
                        trailing.pop();
                    }
                    if !trailing.is_empty() {
                        handler.on_line(&trailing, &outbound_tx, &event_tx).await;
                    }
                }
                break ReadClose::Eof;
            }
            Ok(n) => {
                line_buf.extend_from_slice(&chunk[..n]);
                // Strict LF-only JSONL framing (never split on Unicode U+2028/U+2029).
                while let Some(newline_pos) = line_buf.iter().position(|&b| b == b'\n') {
                    let mut raw_line: Vec<u8> = line_buf.drain(..=newline_pos).collect();
                    raw_line.pop(); // strip '\n'
                    if raw_line.last() == Some(&b'\r') {
                        raw_line.pop(); // strip optional '\r'
                    }
                    if raw_line.is_empty() {
                        continue;
                    }
                    handler.on_line(&raw_line, &outbound_tx, &event_tx).await;
                }
            }
            Err(err) => {
                break ReadClose::Error(err);
            }
        }
    };

    let reason = handler.on_close(close).await;
    let _ = event_tx.send(AcpEvent::Closed { reason }).await;
}
