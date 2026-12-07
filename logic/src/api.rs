//! The node API of the RunHarvester server (same calls and error mapping as `rh-node-core::api`). The HTTP
//! round trip itself is a `Transport` (esp-idf on the device), so request building and parsing run in host tests.

use rh_tunnel_protocol::net_policy::{is_secure_url, Transport as UrlTransport};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{
    device_flow::{DeviceAuth, DeviceCode, Poll},
    Error, Result,
};

pub const CLIENT_ID: &str = "runharvester-node";

const TOKEN_PATH: &str = "/api/v1/node-auth/token";
const DEVICE_PATH: &str = "/api/v1/node-auth/device";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Longest a revoke may take (the factory reset waits for it).
pub const REVOKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const REVOKE_PATH: &str = "/api/v1/node-auth/revoke";
const CONFIG_PATH: &str = "/api/v1/node/config";
const DEVICES_PATH: &str = "/api/v1/node/devices";

#[derive(Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: u64,
}

/// Never prints the tokens.
impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AccountInfo {
    pub user_id: u64,
    pub email: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GatewayConfig {
    pub gateway_url: String,
    #[serde(default)]
    pub min_version: Option<String>,
    #[serde(default)]
    pub account: Option<AccountInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceRegistration {
    pub public_key: String,
    pub name: String,
    pub platform: String,
    pub app_version: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub status: String,
}

pub trait Api {
    /// The server rotates refresh tokens: the returned one replaces the argument.
    fn refresh(&self, refresh_token: &str) -> Result<TokenSet>;
    fn gateway_config(&self, access_token: &str) -> Result<GatewayConfig>;
    fn register_device(&self, access_token: &str, registration: &DeviceRegistration) -> Result<Device>;
    fn revoke(&self, token: &str) -> Result<()>;
}

/// The gateway URL from `node/config` is used for credentials, so it gets the same check as the API URL.
pub fn check_gateway_url(url: &str) -> Result<()> {
    check(url, UrlTransport::WebSocket)
}

/// Same check for the API URL: tokens and the registration travel there.
pub fn check_api_url(url: &str) -> Result<()> {
    check(url, UrlTransport::Http)
}

fn check(url: &str, transport: UrlTransport) -> Result<()> {
    if is_secure_url(url, transport) {
        Ok(())
    } else {
        Err(Error::InsecureUrl(url.into()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

pub struct Request {
    /// How long the transport waits for the whole exchange; `None` is the transport's own default.
    pub timeout: Option<std::time::Duration>,
    pub method: Method,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait Transport {
    fn send(&self, request: &Request) -> std::result::Result<Response, String>;
}

pub struct HttpApi<T> {
    transport: T,
    api_url: std::sync::Mutex<String>,
}

impl<T: Transport> HttpApi<T> {
    /// Tokens and the device registration travel to `api_url`, so plain text is refused outside loopback.
    pub fn new(transport: T, api_url: &str) -> Result<Self> {
        check_api_url(api_url)?;

        Ok(Self {
            transport,
            api_url: std::sync::Mutex::new(api_url.trim_end_matches('/').to_owned()),
        })
    }

    /// The dev `api <url>` command: same check as at construction, applies to the next call.
    pub fn set_api_url(&self, api_url: &str) -> Result<()> {
        check_api_url(api_url)?;
        *self.api_url.lock().expect("api url lock") = api_url.trim_end_matches('/').to_owned();

        Ok(())
    }

    fn send_raw(&self, request: Request) -> Result<Response> {
        self.transport.send(&request).map_err(Error::Transport)
    }

    fn call<R: DeserializeOwned>(&self, request: Request) -> Result<R> {
        let response = self.send(request)?;

        serde_json::from_slice(&response.body).map_err(|error| Error::Malformed(error.to_string()))
    }

    /// 401 and 400 both mean the sign-in is gone, as in `rh-node-core`.
    fn send(&self, request: Request) -> Result<Response> {
        let response = self.send_raw(request)?;

        match response.status {
            200..=299 => Ok(response),
            401 | 400 => Err(Error::SignedOut),
            status => Err(Error::Status(status)),
        }
    }

    fn request(&self, method: Method, path: &str, access_token: Option<&str>) -> Request {
        let mut headers = vec![("Accept", "application/json".to_owned())];

        if let Some(token) = access_token {
            headers.push(("Authorization", format!("Bearer {token}")));
        }

        Request {
            timeout: None,
            method,
            url: format!("{}{path}", self.api_url.lock().expect("api url lock")),
            headers,
            body: Vec::new(),
        }
    }

    fn form(&self, path: &str, fields: &[(&str, &str)]) -> Request {
        let mut request = self.request(Method::Post, path, None);

        request
            .headers
            .push(("Content-Type", "application/x-www-form-urlencoded".into()));
        request.body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish()
            .into_bytes();
        request
    }
}

impl<T: Transport> Api for HttpApi<T> {
    fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        self.call(self.form(
            TOKEN_PATH,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", CLIENT_ID),
            ],
        ))
    }

    fn gateway_config(&self, access_token: &str) -> Result<GatewayConfig> {
        self.call(self.request(Method::Get, CONFIG_PATH, Some(access_token)))
    }

    fn register_device(&self, access_token: &str, registration: &DeviceRegistration) -> Result<Device> {
        let mut request = self.request(Method::Post, DEVICES_PATH, Some(access_token));

        request.headers.push(("Content-Type", "application/json".into()));
        request.body = serde_json::to_vec(registration).map_err(|error| Error::Malformed(error.to_string()))?;
        self.call(request)
    }

    fn revoke(&self, token: &str) -> Result<()> {
        let mut request = self.form(REVOKE_PATH, &[("token", token)]);

        // Best effort before a factory reset: the owner must not wait long, or pull the plug before the erase.
        request.timeout = Some(REVOKE_TIMEOUT);
        self.send(request).map(drop)
    }
}

/// Device flow. Unlike the refresh grant, HTTP 400 here carries an `error` the flow has to read: it never
/// means the sign-in is lost.
impl<T: Transport> DeviceAuth for HttpApi<T> {
    fn start(&self) -> Result<DeviceCode> {
        let response = self.send_raw(self.form(DEVICE_PATH, &[("client_id", CLIENT_ID)]))?;

        match response.status {
            200..=299 => serde_json::from_slice(&response.body).map_err(|error| Error::Malformed(error.to_string())),
            status => Err(Error::Status(status)),
        }
    }

    fn poll(&self, device_code: &str) -> Result<Poll> {
        #[derive(Deserialize)]
        struct Refusal {
            error: String,
        }

        let response = self.send_raw(self.form(
            TOKEN_PATH,
            &[
                ("grant_type", DEVICE_GRANT),
                ("device_code", device_code),
                ("client_id", CLIENT_ID),
            ],
        ))?;

        match response.status {
            200..=299 => serde_json::from_slice(&response.body)
                .map(Poll::Granted)
                .map_err(|error| Error::Malformed(error.to_string())),
            400 => match serde_json::from_slice::<Refusal>(&response.body)
                .map_err(|error| Error::Malformed(error.to_string()))?
                .error
                .as_str()
            {
                "authorization_pending" => Ok(Poll::Pending),
                "slow_down" => Ok(Poll::SlowDown),
                "expired_token" | "invalid_grant" => Ok(Poll::Expired),
                "access_denied" => Ok(Poll::Denied),
                other => Err(Error::Malformed(format!("unknown device grant error `{other}`"))),
            },
            status => Err(Error::Status(status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    use super::*;
    use crate::{
        account::Account,
        store::{MemoryStore, Store, REFRESH_TOKEN},
    };

    /// Answers every request with a fixed status (or a transport failure) and records what was sent.
    struct FakeTransport {
        reply: std::result::Result<u16, &'static str>,
        sent: Rc<RefCell<Vec<(String, String, String)>>>,
    }

    impl Transport for FakeTransport {
        fn send(&self, request: &Request) -> std::result::Result<Response, String> {
            let content_type = request.headers.iter().find(|(name, _)| *name == "Content-Type");

            self.sent.borrow_mut().push((
                request.url.clone(),
                content_type.map(|(_, value)| value.clone()).unwrap_or_default(),
                String::from_utf8(request.body.clone()).unwrap(),
            ));

            self.reply
                .map(|status| Response {
                    status,
                    body: Vec::new(),
                })
                .map_err(str::to_owned)
        }
    }

    /// Through the real `HttpApi`: only 400/401 on the token endpoint end the sign-in and erase the refresh
    /// token; server errors and a dead network must keep it. Also pins the refresh request on the wire.
    #[test]
    fn token_endpoint_statuses_decide_whether_the_sign_in_survives() {
        let cases = [
            (Ok(400), Error::SignedOut, false),
            (Ok(401), Error::SignedOut, false),
            (Ok(500), Error::Status(500), true),
            (Ok(503), Error::Status(503), true),
            (
                Err("no route to host"),
                Error::Transport("no route to host".into()),
                true,
            ),
        ];

        for (reply, expected, token_kept) in cases {
            let store = Arc::new(MemoryStore::default());
            let sent = Rc::new(RefCell::new(Vec::new()));
            let api = HttpApi::new(
                FakeTransport {
                    reply,
                    sent: sent.clone(),
                },
                "https://api.example.com/",
            )
            .unwrap();
            let account = Account::new(store.clone(), api);

            account.provision("a b+c/=&").unwrap();

            assert_eq!(account.refresh().unwrap_err(), expected, "{reply:?}");
            assert_eq!(store.get(REFRESH_TOKEN).unwrap().is_some(), token_kept, "{reply:?}");
            assert_eq!(
                *sent.borrow(),
                [(
                    "https://api.example.com/api/v1/node-auth/token".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                    "grant_type=refresh_token&refresh_token=a+b%2Bc%2F%3D%26&client_id=runharvester-node".to_owned(),
                )]
            );
        }
    }

    /// The device grant over the real `HttpApi`: the request on the wire, and every `error` of a 400 read as an answer
    /// (it is not a lost sign-in there).
    #[test]
    fn device_grant_answers_are_read_from_the_400_body() {
        struct Canned(std::cell::RefCell<Vec<(u16, &'static str)>>, Rc<RefCell<Vec<String>>>);
        impl Transport for Canned {
            fn send(&self, request: &Request) -> std::result::Result<Response, String> {
                self.1
                    .borrow_mut()
                    .push(format!("{} {}", request.url, String::from_utf8_lossy(&request.body)));
                let (status, body) = self.0.borrow_mut().remove(0);

                Ok(Response {
                    status,
                    body: body.as_bytes().to_vec(),
                })
            }
        }

        let sent = Rc::new(RefCell::new(Vec::new()));
        let api = HttpApi::new(
            Canned(
                RefCell::new(vec![
                    (200, r#"{"device_code":"d1","user_code":"BCDF-GHJK","verification_uri":"https://x.test/d","verification_uri_complete":"https://x.test/d?c=1","expires_in":600,"interval":5}"#),
                    (400, r#"{"error":"authorization_pending"}"#),
                    (400, r#"{"error":"slow_down"}"#),
                    (400, r#"{"error":"expired_token"}"#),
                    (400, r#"{"error":"access_denied"}"#),
                    (400, r#"{"error":"invalid_grant"}"#),
                    (400, r#"{"error":"surprise"}"#),
                    (500, ""),
                    (200, r#"{"access_token":"a","refresh_token":"r","expires_in":900}"#),
                ]),
                sent.clone(),
            ),
            "https://api.example.com",
        )
        .unwrap();

        assert_eq!(api.start().unwrap().user_code, "BCDF-GHJK");
        assert!(matches!(api.poll("d1"), Ok(Poll::Pending)));
        assert!(matches!(api.poll("d1"), Ok(Poll::SlowDown)));
        assert!(matches!(api.poll("d1"), Ok(Poll::Expired)));
        assert!(matches!(api.poll("d1"), Ok(Poll::Denied)));
        assert!(matches!(api.poll("d1"), Ok(Poll::Expired)));
        assert!(matches!(api.poll("d1"), Err(Error::Malformed(_))));
        assert_eq!(api.poll("d1").unwrap_err(), Error::Status(500));
        assert!(matches!(api.poll("d1"), Ok(Poll::Granted(tokens)) if tokens.refresh_token == "r"));
        assert_eq!(
            sent.borrow()[..2],
            [
                "https://api.example.com/api/v1/node-auth/device client_id=runharvester-node".to_owned(),
                "https://api.example.com/api/v1/node-auth/token grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&device_code=d1&client_id=runharvester-node".to_owned(),
            ]
        );
    }

    /// Without `dev-insecure` the product firmware never sends credentials in plain text to a LAN address.
    #[cfg(not(feature = "dev-insecure"))]
    #[test]
    fn plain_text_to_private_addresses_is_refused() {
        struct Never;
        impl Transport for Never {
            fn send(&self, _: &Request) -> std::result::Result<Response, String> {
                unreachable!("must be refused before any request")
            }
        }

        for url in ["http://192.168.1.10:8080", "http://10.0.2.2:3000", "http://172.16.0.5"] {
            assert!(matches!(HttpApi::new(Never, url), Err(Error::InsecureUrl(_))), "{url}");
        }

        for url in [
            "ws://192.168.1.10:8080",
            "ws://10.0.2.2:9000",
            "ws://gateway.example.com",
        ] {
            assert_eq!(check_gateway_url(url), Err(Error::InsecureUrl(url.into())), "{url}");
        }

        assert!(HttpApi::new(Never, "https://api.runharvester.com").is_ok());
        assert!(HttpApi::new(Never, "http://127.0.0.1:3000").is_ok());
        assert!(check_gateway_url("wss://gateway.runharvester.com").is_ok());
    }

    #[cfg(feature = "dev-insecure")]
    #[test]
    fn dev_insecure_allows_private_lan_addresses() {
        assert!(check_gateway_url("ws://192.168.1.10:8080").is_ok());
        assert!(check_gateway_url("ws://gateway.example.com").is_err());
    }
}
