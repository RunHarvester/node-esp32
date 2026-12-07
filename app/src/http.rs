//! `Transport` over esp-idf's HTTP client (HTTPS with the built-in certificate bundle).

use std::{sync::Arc, time::Duration};

use esp_idf_svc::{
    http::{
        client::{Configuration, EspHttpConnection},
        Method,
    },
    sys::esp_crt_bundle_attach,
};
use rh_fw_logic::{
    api::{Method as ApiMethod, Request, Response, Transport},
    dns::Resolver,
    memory::IS_SMALL_BOARD,
};

use crate::doh::DohThread;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Node API answers are tiny; anything bigger is not from the API server.
const MAX_RESPONSE_BYTES: usize = 16 * 1024;

pub struct EspTransport;

/// DNS of the relay: DoH on the S3, through a thread of its own; the C3 has no room for a second TLS session
/// beside the tunnel's and asks the system, as does an S3 that could not start the thread.
pub fn resolver() -> Resolver {
    if IS_SMALL_BOARD {
        return Resolver::system();
    }

    match DohThread::start() {
        Ok(thread) => Resolver::over_doh(Arc::new(thread)),
        Err(error) => {
            log::warn!("no DoH thread ({error}): names are resolved by the system");

            Resolver::system()
        }
    }
}

impl Transport for EspTransport {
    fn send(&self, request: &Request) -> Result<Response, String> {
        let mut connection = EspHttpConnection::new(&Configuration {
            buffer_size: Some(4096),
            buffer_size_tx: Some(2048),
            timeout: Some(request.timeout.unwrap_or(REQUEST_TIMEOUT)),
            crt_bundle_attach: Some(esp_crt_bundle_attach),
            ..Default::default()
        })
        .map_err(|error| error.to_string())?;
        let method = match request.method {
            ApiMethod::Get => Method::Get,
            ApiMethod::Post => Method::Post,
        };
        let length = request.body.len().to_string();
        let mut headers: Vec<(&str, &str)> = request
            .headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();

        if method == Method::Post {
            headers.push(("Content-Length", &length));
        }

        connection
            .initiate_request(method, &request.url, &headers)
            .map_err(|error| error.to_string())?;
        connection.write_all(&request.body).map_err(|error| error.to_string())?;
        connection.initiate_response().map_err(|error| error.to_string())?;

        let status = connection.status();
        let mut body = Vec::new();
        let mut chunk = [0u8; 1024];

        loop {
            let read = connection.read(&mut chunk).map_err(|error| error.to_string())?;

            if read == 0 {
                break;
            }

            body.extend_from_slice(&chunk[..read]);

            if body.len() > MAX_RESPONSE_BYTES {
                return Err("response too large".into());
            }
        }

        Ok(Response { status, body })
    }
}
