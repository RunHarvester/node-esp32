//! Serves one gateway-opened stream: checks the target, connects, and pipes bytes with limits and counters. The
//! behaviour follows `rh-node-core::relay` with two differences: a failed direction ends the other one at once, and a
//! free-memory floor refuses new connections.
//!
//! Privacy: the target host and its addresses are used for the connection only. They are never logged,
//! counted or published; refusals are logged by error kind alone.

use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use futures::{AsyncRead as FuturesRead, AsyncWrite as FuturesWrite};
use rh_tunnel_protocol::{
    net_policy::{is_forbidden_hostname, is_forbidden_ip},
    open::write_frame,
    OpenError, OpenRequest, OpenResponse,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use tokio_util::compat::FuturesAsyncReadCompatExt;

use crate::{
    dns::Resolver,
    gate::Gate,
    memory::MemoryGuard,
    traffic::{Direction, Traffic},
    udp::UdpAssociations,
};

/// Ports a private node connects to.
pub const PRIVATE_MODE_PORTS: &[u16] = &[80, 443];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per direction and connection. Small on purpose: 16 connections x 2 directions live in PSRAM.
pub const RELAY_BUFFER_BYTES: usize = 16 * 1024;
/// After one direction ended cleanly (EOF) the other one gets this long to finish, so a half-open connection cannot
/// keep a stream, a socket and a yamux slot for ever.
const HALF_CLOSE_GRACE: Duration = Duration::from_secs(10);

/// The QEMU user-mode network: the emulator's host is `10.0.2.2`.
#[cfg(all(feature = "qemu", feature = "dev-insecure"))]
fn is_emulator_net(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.octets()[..3] == [10, 0, 2])
}

#[cfg(not(all(feature = "qemu", feature = "dev-insecure")))]
fn is_emulator_net(_: IpAddr) -> bool {
    false
}

/// `rh-tunnel-protocol`'s forbidden addresses, except that the QEMU dev build (`qemu` and `dev-insecure` together)
/// may reach the emulator's host network, which is how the test target is served. Nothing else is relaxed.
pub fn is_forbidden_target(ip: IpAddr) -> bool {
    is_forbidden_ip(ip) && !is_emulator_net(ip)
}

#[derive(Clone)]
pub struct Relay {
    pub gate: Arc<Gate>,
    pub traffic: Arc<Traffic>,
    pub memory: Arc<MemoryGuard>,
    pub resolver: Arc<Resolver>,
    pub udp: Arc<UdpAssociations>,
}

impl Relay {
    /// Answers the open request with the outcome of connecting, then relays an accepted stream.
    pub async fn serve_open<S>(&self, mut stream: S, request: OpenRequest)
    where
        S: FuturesRead + FuturesWrite + Unpin,
    {
        let target = if self.gate.current().is_some() {
            Err(OpenError::Unavailable)
        } else if let Some(free) = self.memory.shortage() {
            // Better a refusal than a reboot.
            log::warn!(
                "refused a proxied connection: low memory (internal {} B, PSRAM {} B free)",
                free.internal,
                free.psram
            );
            Err(OpenError::Unavailable)
        } else {
            connect_target(&self.resolver, &request).await
        };

        match target {
            Err(error) => {
                log::debug!("refused a proxied connection: {error:?}");

                let _ = write_frame(&mut stream, &OpenResponse::refused(error)).await;
            }
            Ok(target) => {
                if write_frame(&mut stream, &OpenResponse::ACCEPTED).await.is_ok() {
                    let _session = self.traffic.start_session();

                    self.pipe(stream.compat(), target).await;
                }
            }
        }
    }

    /// Copies both ways until both sides finish or the node pauses. An error in either direction (the gateway reset
    /// the stream, the target broke the connection) ends the other direction at once: dropping both halves closes the
    /// target socket and the stream, so nothing lingers.
    pub async fn pipe<A, B>(&self, stream: A, target: B)
    where
        A: AsyncRead + AsyncWrite + Unpin,
        B: AsyncRead + AsyncWrite + Unpin,
    {
        let (stream_read, stream_write) = tokio::io::split(stream);
        let (target_read, target_write) = tokio::io::split(target);
        let mut paused = self.gate.subscribe();
        let down = self.copy(stream_read, target_write, Direction::Down);
        let up = self.copy(target_read, stream_write, Direction::Up);

        tokio::pin!(down, up);

        let (down_first, first) = tokio::select! {
            _ = paused.wait_for(|reason| reason.is_some()) => return,
            result = &mut down => (true, result),
            result = &mut up => (false, result),
        };

        if first.is_err() {
            return;
        }

        // EOF: that direction forwarded the close; the other one may still finish, but not for ever.
        let rest = async {
            let _ = if down_first { (&mut up).await } else { (&mut down).await };
        };

        tokio::select! {
            _ = paused.wait_for(|reason| reason.is_some()) => {}
            _ = tokio::time::timeout(HALF_CLOSE_GRACE, rest) => {}
        }
    }

    async fn copy<R, W>(&self, mut reader: R, mut writer: W, direction: Direction) -> io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut buffer = vec![0u8; RELAY_BUFFER_BYTES];

        loop {
            let read = reader.read(&mut buffer).await?;

            if read == 0 {
                // The target socket (`Down` writes to it) is never half-closed: on esp-idf's lwIP a `shutdown(SHUT_WR)`
                // followed by the close corrupts the heap under load (a TCP pcb's guard overwritten, reboot in
                // `tcp_free`; 2-3 per 5 min of 16 downloads, none without it). The target keeps answering until it
                // closes or `HALF_CLOSE_GRACE` runs out, then the socket is closed whole.
                return if direction == Direction::Down {
                    Ok(())
                } else {
                    writer.shutdown().await
                };
            }

            self.gate.throttle(direction, read).await;
            writer.write_all(&buffer[..read]).await?;
            self.traffic.add(direction, read);
        }
    }
}

/// Applies the port and address policy, then connects to the first reachable vetted address.
pub async fn connect_target(resolver: &Resolver, request: &OpenRequest) -> Result<TcpStream, OpenError> {
    if !PRIVATE_MODE_PORTS.contains(&request.port) {
        return Err(OpenError::ForbiddenPort);
    }

    if is_forbidden_hostname(&request.host) {
        return Err(OpenError::ForbiddenAddress);
    }

    // Connecting to the vetted addresses, not the name, leaves no second lookup that could rebind into the LAN.
    for address in resolve_public(resolver, &request.host, request.port).await? {
        if let Ok(Ok(stream)) = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
            let _ = stream.set_nodelay(true);

            return Ok(stream);
        }
    }

    Err(OpenError::ConnectFailed)
}

/// Resolves on the node and refuses when ANY answer is private, local or reserved: a name mixing public and private
/// answers is treated as an attempt to reach the participant's network.
pub async fn resolve_public(resolver: &Resolver, host: &str, port: u16) -> Result<Vec<SocketAddr>, OpenError> {
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<IpAddr> = match literal.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => resolver.lookup(host).await.map_err(|_| OpenError::DnsFailed)?,
    };

    if addresses.is_empty() {
        return Err(OpenError::DnsFailed);
    }

    if addresses.iter().any(|address| is_forbidden_target(*address)) {
        return Err(OpenError::ForbiddenAddress);
    }

    Ok(addresses
        .into_iter()
        .map(|address| SocketAddr::new(address, port))
        .collect())
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };

    use futures::io::Cursor;
    use tokio::io::ReadBuf;

    use super::*;
    use crate::{
        gate::Limits,
        memory::{Free, DEFAULT_FLOOR},
        udp::UdpLimits,
    };

    fn relay(probe: impl Fn() -> Free + Send + Sync + 'static) -> Relay {
        Relay {
            gate: Arc::new(Gate::new(Limits::default())),
            traffic: Arc::new(Traffic::default()),
            memory: Arc::new(MemoryGuard::new(probe, DEFAULT_FLOOR)),
            resolver: Arc::new(Resolver::system()),
            udp: Arc::new(UdpAssociations::new(UdpLimits::S3)),
        }
    }

    fn open(host: &str, port: u16) -> OpenRequest {
        OpenRequest {
            host: host.into(),
            port,
            owner: false,
        }
    }

    /// Reading fails like a reset yamux stream; writes are swallowed.
    struct Reset;

    impl AsyncRead for Reset {
        fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
        }
    }

    impl AsyncWrite for Reset {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn private_targets_are_forbidden_except_the_emulator_host_in_the_qemu_dev_build() {
        // Cleartext guard: the relaxation exists only with `qemu` AND `dev-insecure`, and only for 10.0.2.0/24.
        let relaxed = cfg!(all(feature = "qemu", feature = "dev-insecure"));

        assert_eq!(is_forbidden_target("10.0.2.2".parse().unwrap()), !relaxed);
        assert_eq!(is_forbidden_target("10.0.2.15".parse().unwrap()), !relaxed);

        for ip in [
            "10.0.3.1",
            "10.1.2.2",
            "192.168.1.10",
            "172.16.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "::1",
        ] {
            assert!(is_forbidden_target(ip.parse().unwrap()), "{ip}");
        }

        assert!(!is_forbidden_target("8.8.8.8".parse().unwrap()));
    }

    #[tokio::test]
    async fn low_memory_refuses_a_new_open_without_touching_the_network() {
        // An unreachable floor refuses with `Unavailable`; the target is never looked at.
        let relay = relay(|| Free {
            internal: 1024,
            psram: 1 << 20,
        });
        let mut stream = Cursor::new(Vec::new());

        relay.serve_open(&mut stream, open("example.com", 443)).await;

        let written = stream.into_inner();
        let response: OpenResponse = serde_json::from_slice(&written[2..]).unwrap();

        assert_eq!(response, OpenResponse::refused(OpenError::Unavailable));
        assert_eq!(relay.traffic.active(), 0);
    }

    #[tokio::test]
    async fn a_reset_stream_ends_the_pipe_while_the_target_is_idle() {
        // The target never sends or closes; the gateway resets the stream. The pipe must not wait for the target.
        let relay = relay(|| DEFAULT_FLOOR);
        let (target, _peer_keeps_it_open) = tokio::io::duplex(1024);

        tokio::time::timeout(Duration::from_secs(2), relay.pipe(Reset, target))
            .await
            .expect("a failed stream must end the pipe");
    }

    #[tokio::test]
    async fn the_target_is_not_half_closed_when_the_client_finishes_sending() {
        // lwIP corrupts its heap on a half-close followed by the close: the target sees no EOF, only the full close.
        use tokio::io::AsyncReadExt;

        let relay = relay(|| DEFAULT_FLOOR);
        let client = tokio::io::join(tokio::io::empty(), tokio::io::sink());
        let (target, mut peer) = tokio::io::duplex(1024);
        let pipe = tokio::spawn(async move { relay.pipe(client, target).await });
        let mut byte = [0u8; 1];

        let early = tokio::time::timeout(Duration::from_millis(200), peer.read(&mut byte)).await;

        assert!(early.is_err(), "the target got {early:?} instead of nothing");
        drop(peer);
        tokio::time::timeout(Duration::from_secs(2), pipe)
            .await
            .expect("the target's close ends the pipe")
            .unwrap();
    }
}
