//! One tunnel connection: the signed WebSocket upgrade and the session it carries; the sync-free twin of
//! `rh-node-core::tunnel`. How a byte stream to the gateway comes to be (plain TCP, TLS over esp-idf) is the
//! `Connector`'s business, so the upgrade, its signature and the reading of refusals run in host tests.

use std::{
    future::Future,
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_tungstenite::tungstenite::{
    client::IntoClientRequest,
    http::{HeaderValue, Response, StatusCode},
    Error as WsError,
};
use futures::{AsyncRead, AsyncWrite, AsyncWriteExt, StreamExt};
use rh_tunnel_protocol::{
    constants::{
        CAPABILITY_UDP, DEAD_PEER_AFTER, HEADER_APP_VERSION, HEADER_NODE_CAPABILITIES, HEADER_NODE_ID,
        HEADER_NODE_LIMITS, HEADER_PROTOCOL_VERSION, HEADER_REFUSAL_REASON, HEADER_SIGNATURE, HEADER_TIMESTAMP,
        HTTP_UPGRADE_REQUIRED, KEEPALIVE_INTERVAL, PROTOCOL_VERSION, REFUSAL_CLOCK_SKEW, TUNNEL_PATH,
    },
    net_policy::{is_secure_url, Transport},
    open::{read_frame, write_frame},
    ws::{byte_stream, websocket_config, WsEvent},
    GatewayFrame, NodeKey, OpenResponse, Session, SessionLimits, ShutdownReason,
};
use tokio::{
    sync::mpsc,
    task::{AbortHandle, JoinSet},
};

use crate::{memory::IS_SMALL_BOARD, relay::Relay};

const UPGRADE_TIMEOUT: Duration = Duration::from_secs(20);
const WEBSOCKET_KEY_HEADER: &str = "sec-websocket-key";

/// Silence after which a tunnel is presumed dead (NAT drop, gateway gone): the gateway pings every
/// [`KEEPALIVE_INTERVAL`], so this many missed pings mean nobody is on the other end.
pub const DEAD_PEER_TIMEOUT: Duration = KEEPALIVE_INTERVAL.saturating_mul(DEAD_PEER_AFTER);

/// Stream limits per chip. The 16 of the S3 are measured (`docs/ESP32.md`); the C3 has no PSRAM, so its
/// streams share the internal RAM that on the S3 only the sockets use.
pub const ESP_MAX_STREAMS_S3: usize = 16;
pub const ESP_MAX_STREAMS_C3: usize = 4;

/// Streams that carry data at once, announced to the gateway in `x-rh-node-limits`.
pub const MAX_STREAMS: usize = if IS_SMALL_BOARD {
    ESP_MAX_STREAMS_C3
} else {
    ESP_MAX_STREAMS_S3
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// 401: the access token or the device signature was rejected.
    Unauthorized,
    /// 403: the node was revoked.
    Revoked,
    /// 426: this version is below the gateway's minimum.
    UpdateRequired,
    /// 400 `clock_skew`: the signature timestamp is outside the gateway's window, so the clock here is wrong.
    ClockSkew,
    /// Anything worth retrying: network, TLS, timeouts, 5xx, and 400 for a device signature the gateway did not
    /// accept: the sign-in itself is fine and must be kept.
    Unreachable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelEnd {
    /// The connection ended, or the gateway went silent for longer than the dead-peer timeout.
    Dropped,
    Shutdown(ShutdownReason),
}

/// Opens a byte stream to `host:port`, with TLS (server certificate checked against the trust store) when `tls`.
pub trait Connector {
    type Io: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static;

    fn connect(&self, host: &str, port: u16, tls: bool) -> impl Future<Output = io::Result<Self::Io>>;
}

/// Everything the supervisor needs from "connect to the gateway", so its reactions can be tested without sockets.
pub trait Dialer {
    fn dial(
        &self,
        gateway_url: &str,
        access_token: &str,
        node_id: &str,
        key: &NodeKey,
    ) -> impl Future<Output = Result<Session, ConnectError>>;
}

pub struct WsDialer<C> {
    pub connector: C,
    pub app_version: &'static str,
    pub limits: SessionLimits,
    /// Announce the `udp` capability: the gateway then opens UDP associations; without it, never.
    pub udp: bool,
}

impl<C: Connector> Dialer for WsDialer<C> {
    async fn dial(
        &self,
        gateway_url: &str,
        access_token: &str,
        node_id: &str,
        key: &NodeKey,
    ) -> Result<Session, ConnectError> {
        let url = tunnel_url(gateway_url);

        if !is_secure_url(&url, Transport::WebSocket) {
            return Err(ConnectError::Unreachable(
                "refusing a plain-text gateway URL outside the development network".into(),
            ));
        }

        let parsed = url::Url::parse(&url).map_err(unreachable)?;
        let host = match parsed.host() {
            Some(url::Host::Domain(name)) => name.to_owned(),
            Some(url::Host::Ipv4(ip)) => ip.to_string(),
            Some(url::Host::Ipv6(ip)) => ip.to_string(),
            None => return Err(ConnectError::Unreachable("the gateway URL has no host".into())),
        };
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| ConnectError::Unreachable("the gateway URL has no port".into()))?;
        let mut request = url.as_str().into_client_request().map_err(unreachable)?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let websocket_key = request
            .headers()
            .get(WEBSOCKET_KEY_HEADER)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| ConnectError::Unreachable("the upgrade request has no Sec-WebSocket-Key".into()))?
            .to_owned();
        let auth = key.sign(node_id, timestamp, &websocket_key);
        let headers = request.headers_mut();
        let value = |text: &str| HeaderValue::from_str(text).map_err(unreachable);

        headers.insert("authorization", value(&format!("Bearer {access_token}"))?);
        headers.insert(HEADER_PROTOCOL_VERSION, value(&PROTOCOL_VERSION.to_string())?);
        headers.insert(HEADER_APP_VERSION, value(self.app_version)?);
        headers.insert(HEADER_NODE_ID, value(&auth.node_id)?);
        headers.insert(HEADER_TIMESTAMP, value(&auth.timestamp.to_string())?);
        headers.insert(HEADER_SIGNATURE, value(&auth.signature)?);
        headers.insert(HEADER_NODE_LIMITS, value(&self.limits.header_value())?);

        if self.udp {
            headers.insert(HEADER_NODE_CAPABILITIES, value(CAPABILITY_UDP)?);
        }

        let socket = tokio::time::timeout(UPGRADE_TIMEOUT, async {
            let io = self
                .connector
                .connect(&host, port, parsed.scheme() == "wss")
                .await
                .map_err(unreachable)?;

            match async_tungstenite::client_async_with_config(request, io, Some(websocket_config())).await {
                Ok((socket, _)) => Ok(socket),
                Err(WsError::Http(response)) => Err(refusal(&response)),
                Err(error) => Err(unreachable(error)),
            }
        })
        .await
        .map_err(|_| ConnectError::Unreachable("tunnel upgrade timed out".into()))??;

        let mut stream = byte_stream(socket);

        // The close frame (who closed, code, reason) and protocol errors reach the log only this way.
        if let Some(mut events) = stream.events() {
            tokio::spawn(async move {
                while let Some(event) = events.next().await {
                    if !matches!(event, WsEvent::Ping(_) | WsEvent::Pong(_)) {
                        log::warn!("tunnel websocket: {event:?}");
                    }
                }
            });
        }

        Ok(Session::client_with(stream, self.limits))
    }
}

/// The gateway URL from `/node/config`; a bare origin gets the standard tunnel path.
pub fn tunnel_url(gateway_url: &str) -> String {
    match url::Url::parse(gateway_url) {
        Ok(url) if url.path().is_empty() || url.path() == "/" => {
            format!("{}{TUNNEL_PATH}", gateway_url.trim_end_matches('/'))
        }
        _ => gateway_url.to_owned(),
    }
}

fn refusal(response: &Response<Option<Vec<u8>>>) -> ConnectError {
    match response.status() {
        StatusCode::UNAUTHORIZED => ConnectError::Unauthorized,
        StatusCode::FORBIDDEN => ConnectError::Revoked,
        StatusCode::BAD_REQUEST => {
            let reason = response
                .headers()
                .get(HEADER_REFUSAL_REASON)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("unspecified");

            if reason == REFUSAL_CLOCK_SKEW {
                ConnectError::ClockSkew
            } else {
                ConnectError::Unreachable(format!(
                    "gateway refused the tunnel upgrade (HTTP 400, reason: {reason})"
                ))
            }
        }
        status if status.as_u16() == HTTP_UPGRADE_REQUIRED => ConnectError::UpdateRequired,
        status => ConnectError::Unreachable(format!("gateway answered HTTP {status}")),
    }
}

fn unreachable(error: impl std::fmt::Display) -> ConnectError {
    ConnectError::Unreachable(error.to_string())
}

/// Ends the session's driver (and with it the socket to the gateway) when `serve` is left by any path, its future being
/// dropped included: a dropped `JoinHandle` only detaches the task, so without this a cancelled `serve` would leave the
/// yamux driver running (the supervisor cancels it when the network address changes).
struct EndSession(AbortHandle);

impl Drop for EndSession {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Serves gateway-opened streams until the tunnel drops, the gateway sends a shutdown, or the gateway opens no stream
/// (not even a ping) for `dead_peer_timeout`. However it ends, and also when the future is dropped, the session's
/// driver and every stream task (with its target socket) are aborted.
pub async fn serve(mut session: Session, relay: Relay, dead_peer_timeout: Duration) -> TunnelEnd {
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel(1);
    let silence = tokio::time::sleep(dead_peer_timeout);
    let _session = EndSession(session.driver.abort_handle());
    // Aborts its tasks when dropped.
    let mut streams = JoinSet::new();

    tokio::pin!(silence);

    let end = loop {
        tokio::select! {
            Some(reason) = shutdown_rx.recv() => break TunnelEnd::Shutdown(reason),
            () = &mut silence => {
                log::info!("gateway went silent; treating the tunnel as dead");
                break TunnelEnd::Dropped;
            }
            // Finished streams are collected, or the set would grow for the life of the tunnel.
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
            stream = session.inbound.recv() => match stream {
                Some(stream) => {
                    silence.as_mut().reset(tokio::time::Instant::now() + dead_peer_timeout);
                    streams.spawn(serve_stream(stream, relay.clone(), shutdown_tx.clone()));
                }
                None => {
                    // The driver has ended (it drops `inbound`); its result is the only record of why.
                    match (&mut session.driver).await {
                        Ok(Ok(())) => log::info!("tunnel closed: the connection ended"),
                        Ok(Err(error)) => log::warn!("tunnel closed: {error}"),
                        Err(error) => log::warn!("tunnel closed: driver task {error}"),
                    }
                    break TunnelEnd::Dropped;
                }
            },
        }
    };

    end
}

async fn serve_stream<S>(mut stream: S, relay: Relay, shutdown: mpsc::Sender<ShutdownReason>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match read_frame(&mut stream).await {
        Ok(GatewayFrame::Open(request)) => relay.serve_open(stream, request).await,
        Ok(GatewayFrame::Ping) => {
            if write_frame(&mut stream, &OpenResponse::ACCEPTED).await.is_ok() {
                let _ = stream.close().await;
            }
        }
        Ok(GatewayFrame::Shutdown { reason }) => {
            let _ = shutdown.try_send(reason);
        }
        // The board does not announce `lan`, so the gateway never marks a flow as the owner's: `owner` is not read.
        Ok(GatewayFrame::UdpAssociate { .. }) => relay.serve_udp(stream).await,
        Err(error) => log::debug!("unreadable stream header: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use rh_tunnel_protocol::NodeAuth;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

    use super::*;

    struct Plain;

    impl Connector for Plain {
        type Io = Compat<TcpStream>;

        async fn connect(&self, host: &str, port: u16, tls: bool) -> io::Result<Self::Io> {
            assert!(!tls, "these tests dial ws://");

            Ok(TcpStream::connect((host, port)).await?.compat())
        }
    }

    /// A gateway that reads one upgrade request, answers `response` and returns the request head.
    async fn refusing_gateway(response: &'static str) -> (SocketAddr, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();

            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }

            socket.write_all(response.as_bytes()).await.unwrap();

            String::from_utf8(head).unwrap()
        });

        (address, served)
    }

    fn dialer(udp: bool) -> WsDialer<Plain> {
        WsDialer {
            connector: Plain,
            app_version: "1.2.3",
            limits: SessionLimits::streams(MAX_STREAMS),
            udp,
        }
    }

    #[tokio::test]
    async fn the_upgrade_is_signed_announces_the_stream_limit_and_reads_every_refusal() {
        // At the wire: which answer becomes which `ConnectError`, and the `x-rh-node-limits` header.
        let key = NodeKey::generate();
        let refusals = [
            (
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n",
                ConnectError::Unauthorized,
            ),
            (
                "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n",
                ConnectError::Revoked,
            ),
            (
                "HTTP/1.1 426 Upgrade Required\r\ncontent-length: 0\r\n\r\n",
                ConnectError::UpdateRequired,
            ),
            (
                "HTTP/1.1 400 Bad Request\r\nx-rh-refusal-reason: clock_skew\r\ncontent-length: 0\r\n\r\n",
                ConnectError::ClockSkew,
            ),
        ];

        for (index, (response, expected)) in refusals.into_iter().enumerate() {
            let (address, served) = refusing_gateway(response).await;
            // The `udp` capability goes with the first upgrade and is absent from the second.
            let result = dialer(index == 0)
                .dial(&format!("ws://{address}"), "token-1", "node-1", &key)
                .await;

            assert_eq!(result.err(), Some(expected), "{response}");

            let head = served.await.unwrap();

            if index == 1 {
                assert!(!head.to_ascii_lowercase().contains("x-rh-node-capabilities"), "{head}");
            }

            if index == 0 {
                let lower = head.to_ascii_lowercase();

                assert!(lower.contains("x-rh-node-capabilities: udp"), "{head}");

                assert!(lower.starts_with("get /v1/tunnel http/1.1"), "{head}");
                assert!(lower.contains("authorization: bearer token-1"));
                assert!(lower.contains("x-rh-node-limits: streams=16"));
                assert!(lower.contains(&format!("x-rh-protocol-version: {PROTOCOL_VERSION}")));

                // The device signature verifies against the public key and the request's own websocket key.
                let header = |name: &str| {
                    head.lines()
                        .find_map(|line| {
                            let (found, value) = line.split_once(": ")?;

                            found.eq_ignore_ascii_case(name).then(|| value.to_owned())
                        })
                        .unwrap()
                };
                let auth = NodeAuth {
                    node_id: header("x-rh-node-id"),
                    timestamp: header("x-rh-node-timestamp").parse().unwrap(),
                    websocket_key: header("sec-websocket-key"),
                    signature: header("x-rh-node-signature"),
                };
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();

                assert_eq!(auth.node_id, "node-1");
                assert_eq!(auth.verify(&key.public_key(), now), Ok(()));
            }
        }

        // Refusals that keep the sign-in and are retried.
        for response in [
            "HTTP/1.1 400 Bad Request\r\nx-rh-refusal-reason: device_signature\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n",
        ] {
            let (address, _served) = refusing_gateway(response).await;
            let result = dialer(false)
                .dial(&format!("ws://{address}"), "token-1", "node-1", &key)
                .await;

            assert!(matches!(result.err(), Some(ConnectError::Unreachable(_))), "{response}");
        }
    }

    #[tokio::test]
    async fn plain_text_to_a_public_gateway_is_refused_before_any_connection() {
        let result = dialer(false)
            .dial("ws://gateway.example.com", "token", "node-1", &NodeKey::generate())
            .await;

        assert!(matches!(result.err(), Some(ConnectError::Unreachable(reason)) if reason.contains("plain-text")));
    }
}
