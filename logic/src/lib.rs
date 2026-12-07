//! Firmware logic with no esp-idf dependency, so `cargo test` runs it on the host. The firmware binary plugs in NVS
//! (`Store`), esp-idf HTTP (`Transport`) and sockets/TLS (`tunnel::Connector`); the semantics mirror `rh-node-core`
//! (account, API, backoff, tunnel, relay, limits, node state).

pub mod account;
pub mod api;
pub mod backoff;
pub mod bandwidth;
pub mod config;
pub mod device_flow;
pub mod dns;
pub mod exit_ip;
pub mod gate;
pub mod lte;
pub mod memory;
pub mod model;
pub mod ota;
pub mod portal;
pub mod relay;
pub mod serial;
pub mod setup;
pub mod store;
pub mod supervisor;
pub mod ticker;
pub mod traffic;
pub mod tunnel;
pub mod udp;

/// Value of the `platform` field sent when the device is registered.
pub const PLATFORM: &str = "esp32s3-tdisplay";

/// Default device name `NerdMiner-XXXX`, XXXX is the tail of the MAC.
pub fn default_name(mac: [u8; 6]) -> String {
    format!("NerdMiner-{:02X}{:02X}", mac[4], mac[5])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The sign-in is gone: 401, or 400 `invalid_grant` on a token call.
    SignedOut,
    /// Nothing to sign in with yet (no refresh token stored).
    NotProvisioned,
    Status(u16),
    Transport(String),
    Malformed(String),
    Store(String),
    /// Plain-text URL to a non-loopback host in a build without `dev-insecure`.
    InsecureUrl(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignedOut => write!(f, "server rejected the credentials (401/400)"),
            Self::NotProvisioned => write!(f, "not provisioned"),
            Self::Status(status) => write!(f, "server answered {status}"),
            Self::Transport(error) => write!(f, "transport: {error}"),
            Self::Malformed(error) => write!(f, "malformed response: {error}"),
            Self::Store(error) => write!(f, "storage: {error}"),
            Self::InsecureUrl(url) => write!(f, "refusing plain-text url {url}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
