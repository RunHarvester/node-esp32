//! Small HTTPS requests the node makes for itself: its exit address and the dev `tlscheck`. Both go through the
//! same certificate-verifying TLS as the `wss://` tunnel and carry no credentials.

use std::time::Duration;

use futures::{AsyncReadExt, AsyncWriteExt};
use rh_fw_logic::{
    exit_ip::{parse_trace, ExitAddress, TRACE_HOST, TRACE_PATH},
    tunnel::Connector,
};

use crate::dial::EspConnector;

const TIMEOUT: Duration = Duration::from_secs(15);
/// The trace is a few hundred bytes; anything bigger is not it.
const MAX_RESPONSE_BYTES: usize = 4096;

/// `GET /` over HTTPS; the status code and the body (at most [`MAX_RESPONSE_BYTES`]).
async fn https_get(host: &str, path: &str) -> anyhow::Result<(u16, String)> {
    let mut io = tokio::time::timeout(TIMEOUT, EspConnector.connect(host, 443, true)).await??;

    io.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\nConnection: close\r\n\r\n").as_bytes())
        .await?;

    let mut response = Vec::new();
    let mut chunk = [0u8; 1024];

    // A server that closes without a TLS close_notify ends the loop with an error after the data: keep what came.
    while response.len() < MAX_RESPONSE_BYTES {
        match tokio::time::timeout(TIMEOUT, io.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(read)) => response.extend_from_slice(&chunk[..read]),
        }
    }

    let text = String::from_utf8_lossy(&response);
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("no HTTP status in the answer"))?;
    let body = text.split_once("\r\n\r\n").map_or("", |(_, body)| body);

    Ok((status, body.to_owned()))
}

/// The address websites see when traffic leaves through this node, and its country.
pub async fn exit_address() -> anyhow::Result<ExitAddress> {
    let (status, body) = https_get(TRACE_HOST, TRACE_PATH).await?;

    anyhow::ensure!(status == 200, "the exit address trace answered {status}");

    parse_trace(&body).ok_or_else(|| anyhow::anyhow!("the exit address trace had no ip"))
}

/// Dev `tlscheck <host>`: the handshake, with the certificate checked against the bundle, then one request.
#[cfg(feature = "dev-insecure")]
pub async fn tls_check(host: &str) {
    match https_get(host, "/").await {
        Ok((status, _)) => log::info!("tlscheck: TLS handshake and certificate check passed, HTTPS answered {status}"),
        Err(error) => log::warn!("tlscheck: failed: {error}"),
    }
}
