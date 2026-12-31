//! Framed JSON-line helpers and unified async stream wrapper (`Unix`, `Tcp`, `Mux`).
use serde_json::Value;
use std::{
    io::{self, Write},
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf,
};

pub const MAX_FRAME_BYTES: usize = 48 * 1024 * 1024;
pub const ZSTD_FRAME_MAGIC: u8 = 0x1f;
pub const ZSTD_COMPRESS_MIN_BYTES: usize = 1024;

/// Framing and compression statistics for a single written JSON-RPC frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameWriteStats {
    pub raw_bytes: usize,
    pub wire_bytes: usize,
    pub compressed: bool,
}

/// Framing and compression statistics for a single read JSON-RPC frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameReadStats {
    pub raw_bytes: usize,
    pub wire_bytes: usize,
    pub compressed: bool,
}

/// Returns `true` for sensitive secret/authentication RPCs that must never be compressed
/// on the wire (both requests and responses) to avoid compression side-channels.
pub fn is_compression_excluded_method(method: &str) -> bool {
    method.starts_with("env.")
        || method.starts_with("device.")
        || method.starts_with("auth.")
        || method.starts_with("web.pair.")
        || method.starts_with("web.session.")
        || method.starts_with("web.cloudflare.")
}

/// Prepends already-buffered prefix bytes ahead of an async stream.
/// Used when switching a buffered TCP connection into `yamux/1` multiplexing
/// or when preserving leftover bytes read past an initial JSON line.
pub struct PrefixedStream<T> {
    prefix: io::Cursor<Vec<u8>>,
    inner: T,
}

impl<T> PrefixedStream<T> {
    pub fn new(prefix: Vec<u8>, inner: T) -> Self {
        Self {
            prefix: io::Cursor::new(prefix),
            inner,
        }
    }

    pub fn has_buffered(&self) -> bool {
        (self.prefix.position() as usize) < self.prefix.get_ref().len()
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for PrefixedStream<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let pos = self.prefix.position() as usize;
        let len = self.prefix.get_ref().len();
        if pos < len && buf.remaining() > 0 {
            let remaining = &self.prefix.get_ref()[pos..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.prefix.set_position((pos + to_copy) as u64);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Marker trait for type-erased async bidirectional byte streams (e.g., simulated TCP in DST).
pub trait AsyncIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncIo for T {}

/// Unified asynchronous bidirectional stream over Unix sockets, TCP sockets, `yamux/1` sub-streams,
/// or type-erased custom async streams.
pub enum TransportStream {
    Unix(tokio::net::UnixStream),
    Tcp(PrefixedStream<tokio::net::TcpStream>),
    Mux(crate::mux::MuxStream),
    Boxed(PrefixedStream<Box<dyn AsyncIo>>),
}

impl TransportStream {
    pub fn tcp(stream: tokio::net::TcpStream) -> Self {
        Self::Tcp(PrefixedStream::new(Vec::new(), stream))
    }

    pub fn tcp_prefixed(prefix: Vec<u8>, stream: tokio::net::TcpStream) -> Self {
        Self::Tcp(PrefixedStream::new(prefix, stream))
    }

    pub fn boxed<S: AsyncIo + 'static>(stream: S) -> Self {
        Self::Boxed(PrefixedStream::new(Vec::new(), Box::new(stream)))
    }

    pub fn boxed_prefixed<S: AsyncIo + 'static>(prefix: Vec<u8>, stream: S) -> Self {
        Self::Boxed(PrefixedStream::new(prefix, Box::new(stream)))
    }
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Mux(s) => Pin::new(s).poll_read(cx, buf),
            Self::Boxed(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Mux(s) => Pin::new(s).poll_write(cx, buf),
            Self::Boxed(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Mux(s) => Pin::new(s).poll_flush(cx),
            Self::Boxed(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Mux(s) => Pin::new(s).poll_shutdown(cx),
            Self::Boxed(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let mut buf = io::BufWriter::with_capacity(64 * 1024, writer);
    serde_json::to_writer(&mut buf, value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    buf.write_all(b"\n")?;
    buf.flush()
}

pub async fn write_json_line_async<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
) -> io::Result<()> {
    let _ = write_json_frame_async(writer, value, false).await?;
    Ok(())
}

pub async fn write_json_frame_async<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
    compress_zstd: bool,
) -> io::Result<FrameWriteStats> {
    let mut raw =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    raw.push(b'\n');
    let raw_bytes = raw.len();
    if compress_zstd
        && raw_bytes > ZSTD_COMPRESS_MIN_BYTES
        && let Ok(compressed) = zstd::bulk::compress(&raw, 1)
    {
        let wire_bytes = 5 + compressed.len();
        if wire_bytes < raw_bytes
            && let Ok(len_u32) = u32::try_from(compressed.len())
        {
            let mut frame = Vec::with_capacity(wire_bytes);
            frame.push(ZSTD_FRAME_MAGIC);
            frame.extend_from_slice(&len_u32.to_be_bytes());
            frame.extend_from_slice(&compressed);
            canban_types::dst_assert!(
                frame[0] == ZSTD_FRAME_MAGIC && frame.len() == wire_bytes && wire_bytes < raw_bytes,
                "transport frame encode invariant violated: zstd frame len={} wire_bytes={} raw_bytes={}",
                frame.len(),
                wire_bytes,
                raw_bytes
            );
            writer.write_all(&frame).await?;
            writer.flush().await?;
            return Ok(FrameWriteStats {
                raw_bytes,
                wire_bytes,
                compressed: true,
            });
        }
    }
    canban_types::dst_assert!(
        raw_bytes > 0 && raw.last() == Some(&b'\n'),
        "transport frame encode invariant violated: raw json line len={raw_bytes}"
    );
    writer.write_all(&raw).await?;
    writer.flush().await?;
    Ok(FrameWriteStats {
        raw_bytes,
        wire_bytes: raw_bytes,
        compressed: false,
    })
}

fn decompress_zstd_bounded(compressed: &[u8], max_bytes: usize) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut decoder = zstd::stream::read::Decoder::new(compressed)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let max_window_log = max_bytes
        .max(1024)
        .checked_next_power_of_two()
        .map_or(26, usize::trailing_zeros)
        .clamp(10, 26);
    decoder
        .window_log_max(max_window_log)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut out = Vec::new();
    decoder
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if out.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Decompressed zstd JSON-RPC frame exceeds size limit",
        ));
    }
    Ok(out)
}

pub async fn read_bounded_line_with_stats<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<(String, FrameReadStats)>> {
    let first_is_zstd = {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(None);
        }
        available[0] == ZSTD_FRAME_MAGIC
    };
    if first_is_zstd {
        reader.consume(1);
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid zstd frame length: {len} (max {max_bytes})"),
            ));
        }
        let mut compressed = Vec::with_capacity(len.min(64 * 1024));
        AsyncReadExt::take(&mut *reader, len as u64)
            .read_to_end(&mut compressed)
            .await?;
        if compressed.len() != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Truncated zstd JSON-RPC frame",
            ));
        }
        let decompressed = decompress_zstd_bounded(&compressed, max_bytes)?;
        let raw_bytes = decompressed.len();
        let s = String::from_utf8(decompressed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        canban_types::dst_assert!(
            raw_bytes <= max_bytes && len > 0 && len <= max_bytes,
            "transport zstd decode invariant violated: raw_bytes={raw_bytes}, wire_payload={len}, max_bytes={max_bytes}"
        );
        return Ok(Some((
            s,
            FrameReadStats {
                raw_bytes,
                wire_bytes: 5 + len,
                compressed: true,
            },
        )));
    }

    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(None);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = pos + 1;
            if buf.len() + take_len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "JSON-RPC frame exceeds 48 MiB limit",
                ));
            }
            buf.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            let raw_bytes = buf.len();
            let s = String::from_utf8(buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            canban_types::dst_assert!(
                raw_bytes > 0 && raw_bytes <= max_bytes && s.ends_with('\n'),
                "transport line decode invariant violated: raw_bytes={raw_bytes}, max_bytes={max_bytes}"
            );
            return Ok(Some((
                s,
                FrameReadStats {
                    raw_bytes,
                    wire_bytes: raw_bytes,
                    compressed: false,
                },
            )));
        }
        if buf.len() + available.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "JSON-RPC frame exceeds 48 MiB limit",
            ));
        }
        buf.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
}

pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    Ok(read_bounded_line_with_stats(reader, max_bytes)
        .await?
        .map(|(line, _)| line))
}

/// Synchronous equivalent of [`read_bounded_line`] supporting both zstd-compressed frames
/// and newline-delimited JSON lines.
pub fn read_bounded_line_sync<R: io::BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let first_is_zstd = {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(None);
        }
        available[0] == ZSTD_FRAME_MAGIC
    };
    if first_is_zstd {
        reader.consume(1);
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid zstd frame length: {len} (max {max_bytes})"),
            ));
        }
        use std::io::Read as _;
        let mut compressed = Vec::with_capacity(len.min(64 * 1024));
        io::Read::take(&mut *reader, len as u64).read_to_end(&mut compressed)?;
        if compressed.len() != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Truncated zstd JSON-RPC frame",
            ));
        }
        let decompressed = decompress_zstd_bounded(&compressed, max_bytes)?;
        let s = String::from_utf8(decompressed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        return Ok(Some(s));
    }

    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(None);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = pos + 1;
            if buf.len() + take_len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "JSON-RPC frame exceeds 48 MiB limit",
                ));
            }
            buf.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            let s = String::from_utf8(buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(Some(s));
        }
        if buf.len() + available.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "JSON-RPC frame exceeds 48 MiB limit",
            ));
        }
        buf.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
}
