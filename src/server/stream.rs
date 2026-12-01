use std::io;
use std::time::Instant;

use crate::config::tls::ServerTlsConfig;
use crate::errors::Error;
use crate::messages::{configure_tcp_socket, configure_unix_socket, ssl_request, MAX_MESSAGE_SIZE};

use bytes::BytesMut;
use pin_project_lite::pin_project;
use tokio::io::{AsyncBufRead, AsyncRead, AsyncReadExt, AsyncWrite, BufReader, BufWriter, ReadBuf};
use tokio::net::{TcpStream, UnixStream};
use tokio_native_tls::TlsStream;

pin_project! {
    #[project = StreamInnerProj]
    #[derive(Debug)]
    pub enum StreamInner {
        TCPPlain {
            #[pin]
            stream: TcpStream,
        },
        TCPTls {
            #[pin]
            stream: TlsStream<TcpStream>,
        },
        UnixSocket {
            #[pin]
            stream: UnixStream,
        },
    }
}

impl AsyncWrite for StreamInner {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, std::io::Error>> {
        let this = self.project();
        match this {
            StreamInnerProj::TCPPlain { stream } => stream.poll_write(cx, buf),
            StreamInnerProj::TCPTls { stream } => stream.poll_write(cx, buf),
            StreamInnerProj::UnixSocket { stream } => stream.poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        let this = self.project();
        match this {
            StreamInnerProj::TCPPlain { stream } => stream.poll_flush(cx),
            StreamInnerProj::TCPTls { stream } => stream.poll_flush(cx),
            StreamInnerProj::UnixSocket { stream } => stream.poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        let this = self.project();
        match this {
            StreamInnerProj::TCPPlain { stream } => stream.poll_shutdown(cx),
            StreamInnerProj::TCPTls { stream } => stream.poll_shutdown(cx),
            StreamInnerProj::UnixSocket { stream } => stream.poll_shutdown(cx),
        }
    }
}

impl AsyncRead for StreamInner {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.project();
        match this {
            StreamInnerProj::TCPPlain { stream } => stream.poll_read(cx, buf),
            StreamInnerProj::TCPTls { stream } => stream.poll_read(cx, buf),
            StreamInnerProj::UnixSocket { stream } => stream.poll_read(cx, buf),
        }
    }
}

impl StreamInner {
    pub fn try_write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            StreamInner::TCPPlain { stream } => stream.try_write(buf),
            StreamInner::TCPTls { stream } => {
                let waker = std::task::Waker::noop();
                let mut cx = std::task::Context::from_waker(waker);
                match std::pin::Pin::new(stream).poll_write(&mut cx, buf) {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => {
                        Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
                    }
                }
            }
            StreamInner::UnixSocket { stream } => stream.try_write(buf),
        }
    }

    /// Async write that properly handles TLS back-pressure.
    /// Use this instead of try_write() when in an async context
    /// (e.g., server authentication). try_write() uses a noop waker
    /// for TLS which silently fails on Pending — this method awaits
    /// until the full buffer is written.
    pub async fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        match self {
            StreamInner::TCPPlain { stream } => stream.write_all(buf).await,
            StreamInner::TCPTls { stream } => stream.write_all(buf).await,
            StreamInner::UnixSocket { stream } => stream.write_all(buf).await,
        }
    }

    /// Waits until the server socket becomes readable (data or EOF/error).
    /// Cancel-safe: no data is consumed, only readiness notification.
    pub async fn readable(&self) -> std::io::Result<()> {
        match self {
            StreamInner::TCPPlain { stream } => stream.readable().await,
            StreamInner::TCPTls { stream } => stream.get_ref().get_ref().get_ref().readable().await,
            StreamInner::UnixSocket { stream } => stream.readable().await,
        }
    }

    /// Returns true if this stream uses TLS encryption.
    pub fn is_tls(&self) -> bool {
        matches!(self, StreamInner::TCPTls { .. })
    }

    /// Non-blocking read attempt on the raw socket (bypasses BufStream).
    /// Used to verify that `readable()` readiness is genuine, not spurious
    /// from BufStream buffering. Returns WouldBlock if no data available.
    pub fn try_read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            StreamInner::TCPPlain { stream } => stream.try_read(buf),
            StreamInner::TCPTls { stream } => stream.get_ref().get_ref().get_ref().try_read(buf),
            StreamInner::UnixSocket { stream } => stream.try_read(buf),
        }
    }
}

pub(crate) async fn create_unix_stream_inner(host: &str, port: u16) -> Result<StreamInner, Error> {
    let started = Instant::now();
    let stream = match UnixStream::connect(&format!("{host}/.s.PGSQL.{port}")).await {
        Ok(s) => s,
        Err(err) => {
            log::error!("Failed to connect to Unix socket {host}:{port}: {err}");
            return Err(connect_error_from_io(
                &format!("Unix socket {host}:{port}"),
                err,
            ));
        }
    };

    configure_unix_socket(&stream);

    crate::web::metrics::observe_backend_create_phase(
        "tcp_connect",
        started.elapsed().as_secs_f64(),
    );

    Ok(StreamInner::UnixSocket { stream })
}

pub(crate) async fn create_tcp_stream_inner(
    host: &str,
    port: u16,
    server_tls: &ServerTlsConfig,
    pool_name: &str,
) -> Result<StreamInner, Error> {
    let tcp_started = Instant::now();
    let mut stream = match TcpStream::connect(&format!("{host}:{port}")).await {
        Ok(stream) => stream,
        Err(err) => {
            log::error!("Failed to connect to TCP {host}:{port}: {err}");
            return Err(connect_error_from_io(&format!("{host}:{port}"), err));
        }
    };

    configure_tcp_socket(&stream);

    crate::web::metrics::observe_backend_create_phase(
        "tcp_connect",
        tcp_started.elapsed().as_secs_f64(),
    );

    if !server_tls.mode.sends_ssl_request() {
        log::debug!(
            "tls negotiation skipped, server_tls_mode={} host={host} port={port}",
            server_tls.mode
        );
        return Ok(StreamInner::TCPPlain { stream });
    }

    log::debug!(
        "tls negotiation started, server_tls_mode={} host={host} port={port}",
        server_tls.mode
    );
    let tls_started = Instant::now();
    ssl_request(&mut stream).await?;

    let response = match stream.read_u8().await {
        Ok(response) => {
            log::debug!(
                "tls negotiation response={} (0x{:02x}) host={host} port={port}",
                response as char,
                response
            );
            response as char
        }
        Err(err) => {
            log::error!("Failed to read TLS response from {host}:{port}: {err}");
            return Err(Error::SocketError(format!(
                "Failed to read TLS response from {host}:{port}: {err}"
            )));
        }
    };

    match response {
        'S' => {
            let connector = server_tls.connector.as_ref().ok_or_else(|| {
                Error::SocketError(format!(
                    "tls connector not configured but server accepted tls, host={host} port={port}"
                ))
            })?;

            let start = Instant::now();
            match connector.connect(host, stream).await {
                Ok(tls_stream) => {
                    let elapsed = start.elapsed();
                    log::info!(
                        "tls connection established, host={host} port={port} server_tls_mode={} handshake_ms={:.1}",
                        server_tls.mode,
                        elapsed.as_secs_f64() * 1000.0
                    );
                    crate::web::metrics::SHOW_SERVER_TLS_HANDSHAKE_DURATION
                        .with_label_values(&[pool_name])
                        .observe(elapsed.as_secs_f64());
                    crate::web::metrics::observe_backend_create_phase(
                        "tls",
                        tls_started.elapsed().as_secs_f64(),
                    );
                    Ok(StreamInner::TCPTls { stream: tls_stream })
                }
                // We do NOT retry on a new plain TCP socket when TLS handshake
                // fails after server responded 'S'. The TCP connection is already
                // consumed by the partial handshake.
                Err(err) => {
                    let elapsed = start.elapsed();
                    log::error!(
                        "tls handshake failed, host={host} port={port} server_tls_mode={} handshake_ms={:.1}: {err}",
                        server_tls.mode,
                        elapsed.as_secs_f64() * 1000.0
                    );
                    crate::web::metrics::SHOW_SERVER_TLS_HANDSHAKE_ERRORS
                        .with_label_values(&[pool_name])
                        .inc();
                    Err(Error::SocketError(format!(
                        "tls handshake failed, host={host} port={port}: {err}"
                    )))
                }
            }
        }
        'N' => {
            if server_tls.mode.requires_tls() {
                log::error!(
                    "tls required but server does not support tls, host={host} port={port} server_tls_mode={}",
                    server_tls.mode
                );
                crate::web::metrics::SHOW_SERVER_TLS_HANDSHAKE_ERRORS
                    .with_label_values(&[pool_name])
                    .inc();
                Err(Error::SocketError(format!(
                    "tls required but server does not support tls, host={host} port={port} server_tls_mode={}",
                    server_tls.mode
                )))
            } else {
                log::info!(
                    "tls not supported by server, falling back to plain tcp, host={host} port={port} server_tls_mode={}",
                    server_tls.mode
                );
                Ok(StreamInner::TCPPlain { stream })
            }
        }
        'E' => Err(Error::SocketError(format!(
            "server sent error response to ssl request, \
             likely does not support ssl or is not a postgresql server, \
             host={host} port={port}"
        ))),
        other => Err(Error::SocketError(format!(
            "unexpected tls negotiation response={} (0x{:02x}) host={host} port={port}",
            other, other as u8
        ))),
    }
}

fn connect_error_from_io(target: &str, err: io::Error) -> Error {
    let msg = format!("Could not connect to {target}: {err}");
    if is_fd_exhaustion_io(&err) {
        Error::ConnectResourceExhausted(msg)
    } else {
        Error::ConnectError(msg)
    }
}

#[cfg(unix)]
fn is_fd_exhaustion_io(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::EMFILE) | Some(libc::ENFILE))
}

#[cfg(not(unix))]
fn is_fd_exhaustion_io(_err: &io::Error) -> bool {
    false
}

/// Pure wire-header classifier for buffered backend bytes during non-blocking
/// pipeline probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameProbe {
    /// Complete frame (`1 + msg_len` bytes) is buffered and ready to read without blocking.
    Ready,
    /// Partial header or frame (`< target` bytes) is buffered; continue polling the socket
    /// until `target` bytes arrive or `StreamInner` returns `Poll::Pending`.
    NeedMore(usize),
    /// Valid header for a large streaming message (`'D'`/`'d'`/`'V'` above `prefetch_cap`);
    /// leave untouched until `Flush`/`Sync` invokes `server.recv()` streaming.
    LargeStreaming,
    /// Malformed frame length (`< 4` or `> MAX_MESSAGE_SIZE`).
    InvalidLength(i32),
}

pub(crate) fn inspect_buffered_frame(buf: &[u8], max_message_size: i32) -> FrameProbe {
    if buf.len() < 5 {
        return FrameProbe::NeedMore(5);
    }
    let code = buf[0] as char;
    let msg_len = i32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
    if msg_len < 4 {
        return FrameProbe::InvalidLength(msg_len);
    }
    // Preserve recv()'s streaming exception for DataRow ('D'), CopyData ('d'), and
    // FunctionCallResponse ('V') above `max_message_size`, including frames > MAX_MESSAGE_SIZE.
    if max_message_size > 0 && msg_len > max_message_size && matches!(code, 'D' | 'd' | 'V') {
        return FrameProbe::LargeStreaming;
    }
    if msg_len > MAX_MESSAGE_SIZE {
        return FrameProbe::InvalidLength(msg_len);
    }
    let frame_len = 1 + (msg_len as usize);
    if buf.len() >= frame_len {
        FrameProbe::Ready
    } else {
        FrameProbe::NeedMore(frame_len)
    }
}

/// Result of non-blockingly probing [`ServerStream`] for a complete backend frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    /// At least one complete frame is buffered and ready to consume without blocking.
    Ready,
    /// A partial frame is buffered in `prefetch` and the inner socket hit `WouldBlock`
    /// (`Poll::Pending`), clearing readiness so `server_readable()` wakes when more bytes arrive.
    PartialWouldBlock,
    /// Header of a large streaming frame (`> prefetch_cap`) is buffered; defer to `recv()`.
    LargeStreaming,
    /// Malformed frame length (`< 4` or `> MAX_MESSAGE_SIZE`).
    InvalidLength(i32),
    /// Backend closed the connection (`EOF` at frame boundary or mid-frame).
    Closed,
}

/// Buffered server stream with non-blocking frame-prefetch capability for
/// extended-query pipelining.
///
/// `tokio::io::BufStream` alone stops polling the inner socket once its internal
/// 8 KiB buffer holds at least 1 byte (`pos < cap`). When PostgreSQL flushes its
/// 8 KiB `PqSendBuffer` mid-frame (`pqcomm.c:1285-1315`), draining `BufStream`'s
/// slice into `prefetch` and polling `StreamInner` until `Poll::Pending`:
/// 1. clears Tokio's socket readiness (`WouldBlock`) so `server_readable()` does
///    not spin while waiting for the rest of the frame, and
/// 2. keeps `server_readable()` active so if PostgreSQL subsequently flushes the
///    remainder of the frame plus an `ErrorResponse` without waiting for client
///    `Sync`, `recv_available()` resumes immediately instead of deadlocking.
#[derive(Debug)]
pub(crate) struct ServerStream {
    inner: BufReader<BufWriter<StreamInner>>,
    prefetch: BytesMut,
}

impl ServerStream {
    pub(crate) fn new(stream: StreamInner) -> Self {
        Self {
            inner: BufReader::new(BufWriter::new(stream)),
            prefetch: BytesMut::new(),
        }
    }

    #[inline]
    pub(crate) fn get_ref(&self) -> &StreamInner {
        self.inner.get_ref().get_ref()
    }

    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut StreamInner {
        self.inner.get_mut().get_mut()
    }

    #[inline]
    pub(crate) fn has_buffered_read_data(&self) -> bool {
        !self.prefetch.is_empty() || !self.inner.buffer().is_empty()
    }

    /// Non-blockingly check/top-up buffered read bytes until either a complete frame
    /// (or terminal error/EOF/large-streaming header) is buffered, or the underlying
    /// `StreamInner` returns `Poll::Pending` (`WouldBlock`).
    pub(crate) fn poll_probe_frame(
        &mut self,
        cx: &mut std::task::Context<'_>,
        max_message_size: i32,
    ) -> std::task::Poll<io::Result<ProbeOutcome>> {
        if self.prefetch.is_empty() {
            if !self.inner.buffer().is_empty() {
                match inspect_buffered_frame(self.inner.buffer(), max_message_size) {
                    FrameProbe::Ready => return std::task::Poll::Ready(Ok(ProbeOutcome::Ready)),
                    FrameProbe::InvalidLength(len) => {
                        return std::task::Poll::Ready(Ok(ProbeOutcome::InvalidLength(len)));
                    }
                    FrameProbe::LargeStreaming => {
                        return std::task::Poll::Ready(Ok(ProbeOutcome::LargeStreaming));
                    }
                    FrameProbe::NeedMore(_) => {
                        let n = self.inner.buffer().len();
                        self.prefetch.extend_from_slice(self.inner.buffer());
                        std::pin::Pin::new(&mut self.inner).consume(n);
                    }
                }
            } else {
                match std::pin::Pin::new(&mut self.inner).poll_fill_buf(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Err(err)) => return std::task::Poll::Ready(Err(err)),
                    std::task::Poll::Ready(Ok(&[])) => {
                        return std::task::Poll::Ready(Ok(ProbeOutcome::Closed));
                    }
                    std::task::Poll::Ready(Ok(buf)) => {
                        match inspect_buffered_frame(buf, max_message_size) {
                            FrameProbe::Ready => {
                                return std::task::Poll::Ready(Ok(ProbeOutcome::Ready));
                            }
                            FrameProbe::InvalidLength(len) => {
                                return std::task::Poll::Ready(Ok(ProbeOutcome::InvalidLength(
                                    len,
                                )));
                            }
                            FrameProbe::LargeStreaming => {
                                return std::task::Poll::Ready(Ok(ProbeOutcome::LargeStreaming));
                            }
                            FrameProbe::NeedMore(_) => {
                                let n = buf.len();
                                self.prefetch.extend_from_slice(buf);
                                std::pin::Pin::new(&mut self.inner).consume(n);
                            }
                        }
                    }
                }
            }
        } else if !self.inner.buffer().is_empty() {
            let n = self.inner.buffer().len();
            self.prefetch.extend_from_slice(self.inner.buffer());
            std::pin::Pin::new(&mut self.inner).consume(n);
        }

        loop {
            match inspect_buffered_frame(&self.prefetch, max_message_size) {
                FrameProbe::Ready => return std::task::Poll::Ready(Ok(ProbeOutcome::Ready)),
                FrameProbe::InvalidLength(len) => {
                    return std::task::Poll::Ready(Ok(ProbeOutcome::InvalidLength(len)));
                }
                FrameProbe::LargeStreaming => {
                    return std::task::Poll::Ready(Ok(ProbeOutcome::LargeStreaming));
                }
                FrameProbe::NeedMore(_) => {
                    let mut tmp = [0u8; 8192];
                    let mut read_buf = ReadBuf::new(&mut tmp);
                    match std::pin::Pin::new(self.inner.get_mut().get_mut())
                        .poll_read(cx, &mut read_buf)
                    {
                        std::task::Poll::Pending => {
                            return std::task::Poll::Ready(Ok(ProbeOutcome::PartialWouldBlock));
                        }
                        std::task::Poll::Ready(Err(err)) => {
                            return std::task::Poll::Ready(Err(err));
                        }
                        std::task::Poll::Ready(Ok(())) => {
                            let filled = read_buf.filled();
                            if filled.is_empty() {
                                return std::task::Poll::Ready(Ok(ProbeOutcome::Closed));
                            }
                            self.prefetch.extend_from_slice(filled);
                        }
                    }
                }
            }
        }
    }

    /// Non-blockingly check whether any bytes (or EOF/error) are ready while streaming
    /// an active `InFlightLargeFrame`. Hits `Poll::Pending` on `WouldBlock` so socket
    /// readiness is cleared when idle.
    pub(crate) fn poll_has_any_bytes(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<bool> {
        if self.has_buffered_read_data() {
            return std::task::Poll::Ready(true);
        }
        match std::pin::Pin::new(&mut self.inner).poll_fill_buf(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(_) => std::task::Poll::Ready(true),
        }
    }

    /// Non-blockingly append up to `max_bytes` currently-available payload bytes into `dst`,
    /// polling `StreamInner` until `max_bytes` are read, `EOF` is reached (`Ok(0)` when no
    /// bytes were added), or `StreamInner` returns `Poll::Pending` (`WouldBlock`).
    pub(crate) fn poll_read_available_up_to(
        &mut self,
        cx: &mut std::task::Context<'_>,
        max_bytes: usize,
        dst: &mut BytesMut,
    ) -> std::task::Poll<io::Result<usize>> {
        let mut added = 0usize;
        while added < max_bytes {
            let want = max_bytes - added;
            if !self.prefetch.is_empty() {
                let n = want.min(self.prefetch.len());
                let chunk = self.prefetch.split_to(n);
                dst.extend_from_slice(&chunk);
                if self.prefetch.is_empty() && self.prefetch.capacity() > 64 * 1024 {
                    self.prefetch = BytesMut::new();
                }
                added += n;
                continue;
            }
            if !self.inner.buffer().is_empty() {
                let n = want.min(self.inner.buffer().len());
                dst.extend_from_slice(&self.inner.buffer()[..n]);
                std::pin::Pin::new(&mut self.inner).consume(n);
                added += n;
                continue;
            }
            let mut tmp = [0u8; 8192];
            let cap = want.min(tmp.len());
            let mut read_buf = ReadBuf::new(&mut tmp[..cap]);
            match std::pin::Pin::new(self.inner.get_mut().get_mut()).poll_read(cx, &mut read_buf) {
                std::task::Poll::Pending => {
                    return if added > 0 {
                        std::task::Poll::Ready(Ok(added))
                    } else {
                        std::task::Poll::Pending
                    };
                }
                std::task::Poll::Ready(Err(err)) => return std::task::Poll::Ready(Err(err)),
                std::task::Poll::Ready(Ok(())) => {
                    let filled = read_buf.filled();
                    if filled.is_empty() {
                        return std::task::Poll::Ready(Ok(added));
                    }
                    dst.extend_from_slice(filled);
                    added += filled.len();
                }
            }
        }
        std::task::Poll::Ready(Ok(added))
    }
}

impl AsyncRead for ServerStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        if !self.prefetch.is_empty() {
            let to_copy = self.prefetch.len().min(buf.remaining());
            let chunk = self.prefetch.split_to(to_copy);
            buf.put_slice(&chunk);
            if self.prefetch.is_empty() && self.prefetch.capacity() > 64 * 1024 {
                self.prefetch = BytesMut::new();
            }
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ServerStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn connect_error_from_io_keeps_fd_exhaustion_typed() {
        let err = io::Error::from_raw_os_error(libc::EMFILE);

        match connect_error_from_io("127.0.0.1:5432", err) {
            Error::ConnectResourceExhausted(msg) => {
                assert!(msg.contains("127.0.0.1:5432"), "unexpected msg: {msg}");
            }
            other => panic!("expected ConnectResourceExhausted, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn connect_error_from_io_keeps_regular_connect_errors_unreachable() {
        let err = io::Error::from_raw_os_error(libc::ECONNREFUSED);

        match connect_error_from_io("127.0.0.1:5432", err) {
            Error::ConnectError(msg) => {
                assert!(msg.contains("127.0.0.1:5432"), "unexpected msg: {msg}");
            }
            other => panic!("expected ConnectError, got {other:?}"),
        }
    }

    #[test]
    fn inspect_buffered_frame_validates_fragmented_error_response_length_before_ready() {
        // 1-byte fragmented ErrorResponse must wait for the 4-byte length header.
        assert_eq!(
            inspect_buffered_frame(b"E", 1024 * 1024),
            FrameProbe::NeedMore(5)
        );

        // Oversized ErrorResponse length (> MAX_MESSAGE_SIZE) must fail closed immediately.
        let mut oversized = vec![b'E'];
        oversized.extend_from_slice(&(MAX_MESSAGE_SIZE + 1).to_be_bytes());
        assert_eq!(
            inspect_buffered_frame(&oversized, 1024 * 1024),
            FrameProbe::InvalidLength(MAX_MESSAGE_SIZE + 1)
        );

        // Undersized ErrorResponse length (< 4) must fail closed immediately.
        assert_eq!(
            inspect_buffered_frame(&[b'E', 0, 0, 0, 3], 1024 * 1024),
            FrameProbe::InvalidLength(3)
        );

        // Valid 5-byte header without body yet requests exact total frame size.
        assert_eq!(
            inspect_buffered_frame(&[b'E', 0, 0, 0, 12, b'S'], 1024 * 1024),
            FrameProbe::NeedMore(13)
        );

        // Streaming frame types ('D', 'd', 'V') above MAX_MESSAGE_SIZE must still be
        // classified as LargeStreaming when streaming is enabled (`max_message_size > 0`),
        // matching `recv()`, while remaining rejected when streaming is disabled (`0`).
        for tag in [b'D', b'd', b'V'] {
            let mut huge = vec![tag];
            huge.extend_from_slice(&(MAX_MESSAGE_SIZE + 1024).to_be_bytes());
            assert_eq!(
                inspect_buffered_frame(&huge, 1024 * 1024),
                FrameProbe::LargeStreaming
            );
            assert_eq!(
                inspect_buffered_frame(&huge, 0),
                FrameProbe::InvalidLength(MAX_MESSAGE_SIZE + 1024)
            );
        }
    }
}
