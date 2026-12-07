//! UDP associations on the board: the gateway opens a stream with `UdpAssociate`, the board answers
//! and then forwards the datagrams of that stream from one socket, and the answers of the destinations it sent to come
//! back. The twin of `rh-node-core::relay::serve_udp` with the limits of what the board holds: few
//! associations, a small datagram, few destinations, a packet rate, and a refusal, not a reboot, when memory is short.
//! Foreign flows only: UDP 443, public addresses, no LAN (the board does not announce `lan`).
//!
//! Privacy: destinations are used to send and are never logged or counted; refusals are logged by reason alone.

use std::{
    collections::{HashMap, HashSet},
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use futures::{AsyncRead as FuturesRead, AsyncReadExt, AsyncWrite as FuturesWrite};
use rh_tunnel_protocol::{
    net_policy::{is_forbidden_hostname, DEFAULT_UDP_PORTS},
    open::write_frame,
    udp::{write_datagram, Datagram},
    OpenError, OpenResponse,
};
use tokio::net::UdpSocket;

use crate::{
    dns::Resolver,
    memory::{Free, MemoryGuard, IS_SMALL_BOARD},
    relay::{resolve_public, Relay},
    traffic::Direction,
};

// Per-chip association limits. The ESP32-C3 has no UDP until a measurement on it shows room for one association beside four TCP
// streams (>= 48 KiB of internal RAM over the 32 KiB floor); until then its association count is 0.
pub const ESP_MAX_UDP_ASSOCIATIONS_S3: usize = 4;
pub const ESP_MAX_UDP_ASSOCIATIONS_C3: usize = 0;
pub const ESP_MAX_UDP_PEERS_PER_ASSOCIATION_S3: usize = 32;
pub const ESP_MAX_UDP_PEERS_PER_ASSOCIATION_C3: usize = 8;
pub const ESP_UDP_MIN_FREE_INTERNAL_S3: usize = 49_152;
pub const ESP_UDP_MIN_FREE_INTERNAL_C3: usize = 81_920;
pub const ESP_UDP_MIN_FREE_PSRAM_S3: usize = 524_288;
pub const ESP_UDP_MIN_FREE_PSRAM_C3: usize = 0;
pub const ESP_UDP_MAX_DATAGRAM_BYTES: usize = 1500;
pub const ESP_UDP_MAX_PPS_S3: u32 = 500;
pub const ESP_UDP_MAX_PPS_C3: u32 = 200;

/// The longest host the datagram format carries (its length is one byte).
const MAX_HOST_BYTES: usize = 255;
const PORT_BYTES: usize = 2;
/// The stack buffer an oversized datagram is read through to be thrown away.
const SKIP_CHUNK_BYTES: usize = 256;
const MILLIS_PER_SECOND: u64 = 1000;

/// What this board holds of UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpLimits {
    /// Associations at once; they count among the board's streams. Zero: no UDP, and the capability is not announced.
    pub max_associations: usize,
    /// Destinations one association may send to.
    pub max_peers: usize,
    /// Free memory a new association needs at least; below it the association is refused.
    pub min_free: Free,
    /// Packets per second, per direction and association.
    pub max_pps: u32,
}

impl UdpLimits {
    pub const S3: Self = Self {
        max_associations: ESP_MAX_UDP_ASSOCIATIONS_S3,
        max_peers: ESP_MAX_UDP_PEERS_PER_ASSOCIATION_S3,
        min_free: Free {
            internal: ESP_UDP_MIN_FREE_INTERNAL_S3,
            psram: ESP_UDP_MIN_FREE_PSRAM_S3,
        },
        max_pps: ESP_UDP_MAX_PPS_S3,
    };

    pub const C3: Self = Self {
        max_associations: ESP_MAX_UDP_ASSOCIATIONS_C3,
        max_peers: ESP_MAX_UDP_PEERS_PER_ASSOCIATION_C3,
        min_free: Free {
            internal: ESP_UDP_MIN_FREE_INTERNAL_C3,
            psram: ESP_UDP_MIN_FREE_PSRAM_C3,
        },
        max_pps: ESP_UDP_MAX_PPS_C3,
    };

    /// The limits of the chip this firmware is built for.
    pub const BUILD: Self = if IS_SMALL_BOARD { Self::C3 } else { Self::S3 };

    /// Whether the board offers UDP at all: the `udp` capability goes to the gateway only then.
    pub const fn offered(&self) -> bool {
        self.max_associations > 0
    }
}

/// Why an association was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The node is paused (limit, manual pause).
    Paused,
    /// This board has no UDP.
    NotOffered,
    /// [`UdpLimits::max_associations`] are open.
    Full,
    /// Free memory is below [`UdpLimits::min_free`].
    LowMemory(Free),
    NoSocket,
}

/// The open associations against the limit. Taking one is the only way in, and dropping the slot frees it.
pub struct UdpAssociations {
    limits: UdpLimits,
    open: AtomicUsize,
}

pub struct UdpSlot<'a>(&'a AtomicUsize);

impl Drop for UdpSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl UdpAssociations {
    pub fn new(limits: UdpLimits) -> Self {
        Self {
            limits,
            open: AtomicUsize::new(0),
        }
    }

    pub fn limits(&self) -> UdpLimits {
        self.limits
    }

    pub fn open(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }

    /// A place for one more association, or why there is none. Memory is looked at last, once the cheap answers are in.
    pub fn take(&self, memory: &MemoryGuard) -> Result<UdpSlot<'_>, Refusal> {
        if !self.limits.offered() {
            return Err(Refusal::NotOffered);
        }

        if let Some(free) = memory.shortage_below(self.limits.min_free) {
            return Err(Refusal::LowMemory(free));
        }

        let mut open = self.open.load(Ordering::Acquire);

        loop {
            if open >= self.limits.max_associations {
                return Err(Refusal::Full);
            }

            match self
                .open
                .compare_exchange_weak(open, open + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Ok(UdpSlot(&self.open)),
                Err(current) => open = current,
            }
        }
    }
}

/// A token bucket of one second of packets. Integer milli-packets: the C3 has no FPU.
struct PacketCap {
    per_second: u64,
    milli_tokens: u64,
    refilled_at: Instant,
}

impl PacketCap {
    fn new(per_second: u32, now: Instant) -> Self {
        let per_second = u64::from(per_second);

        Self {
            per_second,
            milli_tokens: per_second * MILLIS_PER_SECOND,
            refilled_at: now,
        }
    }

    /// Whether a packet fits under the rate now; it is counted only when it does.
    fn admit(&mut self, now: Instant) -> bool {
        let elapsed = u64::try_from(now.saturating_duration_since(self.refilled_at).as_millis()).unwrap_or(u64::MAX);

        // A sub-millisecond gap keeps its fraction: the clock moves only by the whole milliseconds that were counted.
        if elapsed > 0 {
            self.milli_tokens = self
                .milli_tokens
                .saturating_add(elapsed.saturating_mul(self.per_second))
                .min(self.per_second * MILLIS_PER_SECOND);
            self.refilled_at += Duration::from_millis(elapsed);
        }

        if self.milli_tokens < MILLIS_PER_SECOND {
            return false;
        }

        self.milli_tokens -= MILLIS_PER_SECOND;

        true
    }
}

/// The next datagram of the gateway. `Ok(None)`: its payload was longer than the board takes, so it is read through a
/// small buffer on the stack and thrown away, the stream stays in step, and no step of it allocates: a datagram of 1501
/// or 64 000 bytes costs the heap nothing. A datagram that is kept costs its host and its payload. Errors end the
/// association.
async fn read_bounded<R: FuturesRead + Unpin>(reader: &mut R) -> io::Result<Option<Datagram>> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "malformed datagram");
    let mut length = [0u8; 2];

    reader.read_exact(&mut length).await?;

    let body_len = usize::from(u16::from_be_bytes(length));
    let mut host_len = [0u8; 1];

    reader.read_exact(&mut host_len).await?;

    let host_len = usize::from(host_len[0]);
    let head_len = 1 + host_len + PORT_BYTES;

    if host_len == 0 || body_len < head_len {
        return Err(malformed());
    }

    let mut head = [0u8; MAX_HOST_BYTES + PORT_BYTES];
    let head = &mut head[..host_len + PORT_BYTES];

    reader.read_exact(head).await?;

    let payload_len = body_len - head_len;

    if payload_len > ESP_UDP_MAX_DATAGRAM_BYTES {
        let mut chunk = [0u8; SKIP_CHUNK_BYTES];
        let mut left = payload_len;

        while left > 0 {
            let take = left.min(SKIP_CHUNK_BYTES);

            reader.read_exact(&mut chunk[..take]).await?;
            left -= take;
        }

        return Ok(None);
    }

    let (host, port) = head.split_at(host_len);
    let mut payload = vec![0u8; payload_len];

    reader.read_exact(&mut payload).await?;

    Ok(Some(Datagram {
        host: String::from_utf8(host.to_vec()).map_err(|_| malformed())?,
        port: u16::from_be_bytes([port[0], port[1]]),
        payload,
    }))
}

/// The address a datagram goes to: UDP 443 only, a name that is not the local network's, and no answer of the lookup
/// that is private, local or reserved. The socket is IPv4, so an IPv6 answer counts as no answer.
pub async fn resolve_udp_target(resolver: &Resolver, host: &str, port: u16) -> Result<SocketAddr, OpenError> {
    if !DEFAULT_UDP_PORTS.contains(&port) {
        return Err(OpenError::ForbiddenPort);
    }

    if is_forbidden_hostname(host) {
        return Err(OpenError::ForbiddenAddress);
    }

    resolve_public(resolver, host, port)
        .await?
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .ok_or(OpenError::DnsFailed)
}

impl Relay {
    /// A UDP association. Refused with `Unavailable` when the board cannot take one, which the gateway reads as
    /// a node that is full; the board keeps running.
    pub async fn serve_udp<S>(&self, mut stream: S)
    where
        S: FuturesRead + FuturesWrite + Unpin,
    {
        let (_slot, socket) = match self.open_association().await {
            Ok(opened) => opened,
            Err(refusal) => {
                log::warn!("refused a UDP association: {refusal:?}");

                let _ = write_frame(&mut stream, &OpenResponse::refused(OpenError::Unavailable)).await;

                return;
            }
        };

        if write_frame(&mut stream, &OpenResponse::ACCEPTED).await.is_err() {
            return;
        }

        let _session = self.traffic.start_session();
        let (gateway_read, gateway_write) = stream.split();
        let peers = Mutex::new(HashSet::new());
        let mut paused = self.gate.subscribe();

        tokio::select! {
            _ = self.udp_out(gateway_read, &socket, &peers) => {}
            _ = self.udp_in(gateway_write, &socket, &peers) => {}
            _ = paused.wait_for(Option::is_some) => {}
        }
    }

    async fn open_association(&self) -> Result<(UdpSlot<'_>, UdpSocket), Refusal> {
        if self.gate.current().is_some() {
            return Err(Refusal::Paused);
        }

        let slot = self.udp.take(&self.memory)?;
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(|_| Refusal::NoSocket)?;

        Ok((slot, socket))
    }

    /// Gateway to destinations. A datagram that breaks a rule is dropped, as UDP does; the association stays.
    async fn udp_out<R: FuturesRead + Unpin>(
        &self,
        mut gateway: R,
        socket: &UdpSocket,
        peers: &Mutex<HashSet<SocketAddr>>,
    ) {
        let limits = self.udp.limits();
        // One entry per destination the association has used; its size is the number of destinations.
        let mut destinations: HashMap<(String, u16), Option<SocketAddr>> = HashMap::new();
        let mut cap = PacketCap::new(limits.max_pps, Instant::now());

        while let Ok(next) = read_bounded(&mut gateway).await {
            let Some(Datagram { host, port, payload }) = next else {
                continue;
            };
            let key = (host, port);
            let destination = match destinations.get(&key) {
                Some(destination) => *destination,
                None if destinations.len() >= limits.max_peers => continue,
                // A name needs a lookup, which may be a TLS handshake: not with the floor of a connection reached.
                None if self.memory.shortage().is_some() => continue,
                None => {
                    let destination = resolve_udp_target(&self.resolver, &key.0, port).await.ok();

                    destinations.insert(key, destination);

                    destination
                }
            };
            let Some(destination) = destination else {
                continue;
            };

            if !cap.admit(Instant::now()) {
                continue;
            }

            peers.lock().expect("udp peers lock").insert(destination);
            self.gate.throttle(Direction::Down, payload.len()).await;

            if socket.send_to(&payload, destination).await.is_ok() {
                self.traffic.add(Direction::Down, payload.len());
            }
        }
    }

    /// Destinations to the gateway: only those the association sent to may answer, so the open socket is no door for
    /// strangers.
    async fn udp_in<W: FuturesWrite + Unpin>(
        &self,
        mut gateway: W,
        socket: &UdpSocket,
        peers: &Mutex<HashSet<SocketAddr>>,
    ) {
        // One byte over the limit tells a datagram that was cut from one that fits.
        let mut buffer = vec![0u8; ESP_UDP_MAX_DATAGRAM_BYTES + 1];
        let mut cap = PacketCap::new(self.udp.limits().max_pps, Instant::now());

        while let Ok((read, from)) = socket.recv_from(&mut buffer).await {
            let known = peers.lock().expect("udp peers lock").contains(&from);

            if !known || read > ESP_UDP_MAX_DATAGRAM_BYTES || !cap.admit(Instant::now()) {
                continue;
            }

            self.gate.throttle(Direction::Up, read).await;

            let answer = Datagram {
                host: from.ip().to_string(),
                port: from.port(),
                payload: buffer[..read].to_vec(),
            };

            if write_datagram(&mut gateway, &answer).await.is_err() {
                return;
            }

            self.traffic.add(Direction::Up, read);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{net::IpAddr, sync::Arc};

    use futures::io::Cursor;

    use super::*;
    use crate::{
        gate::{Gate, Limits},
        memory::DEFAULT_FLOOR,
        traffic::Traffic,
    };

    const PLENTY: Free = Free {
        internal: 120_000,
        psram: 8 << 20,
    };

    fn relay(free: Free, limits: UdpLimits) -> Relay {
        Relay {
            gate: Arc::new(Gate::new(Limits::default())),
            traffic: Arc::new(Traffic::default()),
            memory: Arc::new(MemoryGuard::new(move || free, DEFAULT_FLOOR)),
            resolver: Arc::new(Resolver::system()),
            udp: Arc::new(UdpAssociations::new(limits)),
        }
    }

    async fn answer_of(relay: &Relay) -> OpenResponse {
        let mut stream = Cursor::new(Vec::new());

        relay.serve_udp(&mut stream).await;

        serde_json::from_slice(&stream.into_inner()[2..]).unwrap()
    }

    /// A board short of memory refuses the new association and goes on; so does a board that is full or has no
    /// UDP (the ESP32-C3). The refusal leaves no trace: no slot taken, no session counted.
    #[tokio::test]
    async fn an_association_the_board_cannot_hold_is_refused_and_leaves_nothing_behind() {
        let refused = OpenResponse::refused(OpenError::Unavailable);

        // Above the connection floor (32 KiB) but below the association's (48 KiB).
        let short = relay(
            Free {
                internal: 40_000,
                ..PLENTY
            },
            UdpLimits::S3,
        );

        assert_eq!(answer_of(&short).await, refused);
        assert_eq!(short.udp.open(), 0);

        let no_udp = relay(PLENTY, UdpLimits::C3);

        assert_eq!(answer_of(&no_udp).await, refused);

        let full = relay(PLENTY, UdpLimits::S3);
        let held: Vec<_> = (0..ESP_MAX_UDP_ASSOCIATIONS_S3)
            .map(|_| full.udp.take(&full.memory).unwrap())
            .collect();

        assert_eq!(answer_of(&full).await, refused);
        assert_eq!(full.udp.take(&full.memory).err(), Some(Refusal::Full));

        drop(held);

        // Room again: the association is accepted, and its slot and session are gone when the stream ends.
        assert_eq!(answer_of(&full).await, OpenResponse::ACCEPTED);
        assert_eq!((full.udp.open(), full.traffic.active()), (0, 0));
        assert_eq!(short.traffic.active(), 0);
    }

    #[test]
    fn the_c3_offers_no_udp_and_the_s3_offers_four_associations() {
        assert!(UdpLimits::S3.offered());
        assert!(
            !UdpLimits::C3.offered(),
            "no measurement on the C3 yet, TCP only"
        );
        assert_eq!(UdpLimits::BUILD, UdpLimits::S3, "host tests build for the S3 limits");
    }

    /// A datagram goes to UDP 443 of a public address and nowhere else, whatever the lookup says.
    #[tokio::test]
    async fn only_udp_443_of_public_addresses_is_a_destination() {
        let resolver = Resolver::with_lookups(
            None,
            Arc::new(|host| {
                Box::pin(async move {
                    let addresses = match host.as_str() {
                        "mixed.example" => vec!["93.184.216.34", "192.168.1.1"],
                        "lan.example" => vec!["10.0.0.7"],
                        "v6.example" => vec!["2606:2800:220:1::1"],
                        _ => vec!["93.184.216.34"],
                    };

                    Ok(crate::dns::Answers {
                        addresses: addresses
                            .into_iter()
                            .map(|address| address.parse::<IpAddr>().unwrap())
                            .collect(),
                        ttl: Duration::from_secs(60),
                    })
                })
            }),
            Duration::from_secs(60),
        );

        let public: SocketAddr = "93.184.216.34:443".parse().unwrap();

        assert_eq!(resolve_udp_target(&resolver, "quic.example", 443).await, Ok(public));
        assert_eq!(resolve_udp_target(&resolver, "93.184.216.34", 443).await, Ok(public));

        for (host, port, error) in [
            ("quic.example", 80, OpenError::ForbiddenPort),
            ("quic.example", 53, OpenError::ForbiddenPort),
            ("93.184.216.34", 8443, OpenError::ForbiddenPort),
            ("localhost", 443, OpenError::ForbiddenAddress),
            ("router.local", 443, OpenError::ForbiddenAddress),
            ("127.0.0.1", 443, OpenError::ForbiddenAddress),
            ("192.168.1.1", 443, OpenError::ForbiddenAddress),
            ("lan.example", 443, OpenError::ForbiddenAddress),
            ("mixed.example", 443, OpenError::ForbiddenAddress),
            ("v6.example", 443, OpenError::DnsFailed),
        ] {
            assert_eq!(
                resolve_udp_target(&resolver, host, port).await,
                Err(error),
                "{host}:{port}"
            );
        }
    }

    #[tokio::test]
    async fn a_datagram_over_the_limit_is_skipped_without_losing_the_stream() {
        let small = Datagram {
            host: "example.com".into(),
            port: 443,
            payload: vec![7; ESP_UDP_MAX_DATAGRAM_BYTES],
        };
        // 1501..=1758 is the range in which the whole body, with the shortest host and with the longest, still fits a
        // buffer the size of the limit plus its header; 65 000 is the format's largest.
        let long_host = "h".repeat(MAX_HOST_BYTES);
        let bigger = |host: &str, payload: usize| Datagram {
            host: host.into(),
            payload: vec![9; payload],
            ..small.clone()
        };
        let skipped = [
            bigger("example.com", ESP_UDP_MAX_DATAGRAM_BYTES + 1),
            bigger("a", 1758 - 4),
            bigger(&long_host, ESP_UDP_MAX_DATAGRAM_BYTES + 1),
            bigger("example.com", SKIP_CHUNK_BYTES * 3 + 1 + ESP_UDP_MAX_DATAGRAM_BYTES),
            bigger("example.com", 65_000),
        ];
        let mut wire = Vec::new();

        for datagram in std::iter::once(&small).chain(&skipped).chain([&small]) {
            wire.extend(datagram.encode().unwrap());
        }

        let mut reader = Cursor::new(wire);

        assert_eq!(read_bounded(&mut reader).await.unwrap(), Some(small.clone()));

        for _ in &skipped {
            assert_eq!(read_bounded(&mut reader).await.unwrap(), None);
        }

        assert_eq!(read_bounded(&mut reader).await.unwrap(), Some(small));
        assert!(
            read_bounded(&mut reader).await.is_err(),
            "the end of the stream ends the association"
        );
    }

    #[test]
    fn the_packet_rate_is_a_ceiling_that_refills_with_time() {
        let start = Instant::now();
        let mut cap = PacketCap::new(ESP_UDP_MAX_PPS_S3, start);
        let admitted = (0..ESP_UDP_MAX_PPS_S3 + 100).filter(|_| cap.admit(start)).count();

        assert_eq!(
            admitted, ESP_UDP_MAX_PPS_S3 as usize,
            "one second of packets, then the excess is dropped"
        );
        assert!(
            cap.admit(start + Duration::from_millis(10)),
            "10 ms bring 5 packets back"
        );
        assert_eq!(
            (0..10).filter(|_| cap.admit(start + Duration::from_millis(10))).count(),
            4
        );
    }
}
