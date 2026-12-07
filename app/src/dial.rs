//! Byte streams to the gateway and to public HTTPS hosts: plain tokio TCP for `ws://` (development only, the logic
//! refuses it otherwise) and esp-idf TLS (mbedTLS with the certificate bundle) over a tokio socket for `wss://`.
//! The server certificate is always verified against the bundle; there is no switch to turn that off.

use std::{
    cell::Cell,
    io,
    os::fd::{AsRawFd, IntoRawFd},
    pin::Pin,
    task::{Context, Poll},
};

use esp_idf_svc::{
    sys::{EspError, ESP_FAIL},
    tls::{Config, EspAsyncTls, PollableSocket, Socket},
};
use futures::{AsyncRead, AsyncWrite};
use rh_fw_logic::tunnel::Connector;
use tokio::{io::Interest, net::TcpStream};
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

fn fail() -> EspError {
    EspError::from_infallible::<ESP_FAIL>()
}

/// A tokio socket that esp-tls can drive: esp-tls reads and writes the descriptor itself, tokio only tells when it
/// is worth trying.
pub struct TokioSocket {
    stream: Option<TcpStream>,
    /// A wait for readability / writability is under way (the task was parked and is polled again).
    reading: Cell<bool>,
    writing: Cell<bool>,
}

impl TokioSocket {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream: Some(stream),
            reading: Cell::new(false),
            writing: Cell::new(false),
        }
    }

    /// esp-tls just found nothing to read (or no room to write) behind tokio's back, so tokio's cached readiness is
    /// stale: when a new wait begins, forget it, then wait for a fresh event. A re-poll of the same wait must keep
    /// the event that woke it, or the wait would never end.
    fn poll_ready(
        &self,
        interest: Interest,
        waiting: &Cell<bool>,
        cx: &mut Context,
        poll: impl FnOnce(&TcpStream, &mut Context) -> Poll<io::Result<()>>,
    ) -> Poll<Result<(), EspError>> {
        let stream = self.stream.as_ref().ok_or_else(fail)?;

        if !waiting.replace(true) {
            let _ = stream.try_io(interest, || Err::<(), _>(io::ErrorKind::WouldBlock.into()));
        }

        match poll(stream, cx) {
            Poll::Ready(result) => {
                waiting.set(false);
                Poll::Ready(result.map_err(|_| fail()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Socket for TokioSocket {
    fn handle(&self) -> i32 {
        self.stream.as_ref().map_or(-1, |stream| stream.as_raw_fd())
    }

    /// esp-tls closes the descriptor when it is destroyed: take it out of tokio without closing it.
    fn release(&mut self) -> Result<(), EspError> {
        if let Some(stream) = self.stream.take() {
            if let Ok(std) = stream.into_std() {
                let _ = std.into_raw_fd();
            }
        }

        Ok(())
    }
}

impl PollableSocket for TokioSocket {
    fn poll_readable(&self, cx: &mut Context) -> Poll<Result<(), EspError>> {
        self.poll_ready(Interest::READABLE, &self.reading, cx, |stream, cx| {
            stream.poll_read_ready(cx)
        })
    }

    fn poll_writable(&self, cx: &mut Context) -> Poll<Result<(), EspError>> {
        self.poll_ready(Interest::WRITABLE, &self.writing, cx, |stream, cx| {
            stream.poll_write_ready(cx)
        })
    }
}

/// One outgoing TLS record: `esp_mbedtls_write` cuts a longer write into records of this size.
const TLS_RECORD: usize = esp_idf_svc::sys::CONFIG_MBEDTLS_SSL_OUT_CONTENT_LEN as usize;

/// An established TLS session.
pub struct TlsIo {
    tls: EspAsyncTls<TokioSocket>,
    /// Length of the write that last returned `Pending`; the retry must be exactly that long (see `poll_write`).
    retry_len: usize,
}

// SAFETY: the mbedTLS context behind `EspAsyncTls` is only ever touched from the one runtime thread (the firmware
// runs a current-thread runtime and never moves a stream to another thread); the bounds exist for `tokio::spawn`
// of the yamux driver, which a current-thread runtime runs on that same thread.
unsafe impl Send for TlsIo {}
unsafe impl Sync for TlsIo {}

impl AsyncRead for TlsIo {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tls).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsIo {
    /// mbedTLS keeps a record it could not send whole (`WANT_WRITE`) and, on the next write, sends that record and
    /// reports the *new* call's length as written. `esp_mbedtls_write` hits that inside a long write too: it returns
    /// the records already sent and leaves the next one queued. Callers retry with the unsent bytes plus whatever they
    /// buffered meanwhile, so a longer retry silently dropped data and the gateway saw garbage ("invalid opcode",
    /// "unmasked frame") under load. One record per call, and a retry exactly as long as the write it repeats, keep
    /// the count true; callers always retry starting with the same bytes.
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let len = if this.retry_len > 0 {
            this.retry_len.min(buf.len())
        } else {
            buf.len().min(TLS_RECORD)
        };
        let result = Pin::new(&mut this.tls).poll_write(cx, &buf[..len]);

        this.retry_len = if result.is_pending() { len } else { 0 };
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tls).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tls).poll_close(cx)
    }
}

pub enum Io {
    Plain(Compat<TcpStream>),
    Tls(Box<TlsIo>),
}

impl AsyncRead for Io {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(&mut **stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Io {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(&mut **stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(&mut **stream).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_close(cx),
            Self::Tls(stream) => Pin::new(&mut **stream).poll_close(cx),
        }
    }
}

pub struct EspConnector;

impl Connector for EspConnector {
    type Io = Io;

    async fn connect(&self, host: &str, port: u16, tls: bool) -> io::Result<Io> {
        let stream = TcpStream::connect((host, port)).await?;

        stream.set_nodelay(true)?;

        if !tls {
            return Ok(Io::Plain(stream.compat()));
        }

        let mut session = EspAsyncTls::adopt(TokioSocket::new(stream)).map_err(io::Error::other)?;

        // The host name is both the SNI and the name the certificate must match; the bundle is the trust store.
        session
            .negotiate(host, &Config::new())
            .await
            .map_err(|error| io::Error::other(format!("TLS handshake failed: {error}")))?;

        Ok(Io::Tls(Box::new(TlsIo {
            tls: session,
            retry_len: 0,
        })))
    }
}
