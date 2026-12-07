//! The product addresses the firmware talks to. A release build uses the defaults; a development build replaces them
//! at build time with environment variables, e.g. `RH_API_URL=http://10.0.2.2:3000` for the QEMU fake backend. A
//! plain-text URL is only accepted by a `dev-insecure` build, and only to a LAN address.

/// The node API (device pairing, token refresh, node configuration).
pub const DEFAULT_API_URL: &str = "https://api.runharvester.com";

/// Where the signed OTA manifest lives; it is shared with the desktop updater.
pub use rh_node_update::DEFAULT_MANIFEST_URL;

/// The API URL of this build: `RH_API_URL` at build time, else [`DEFAULT_API_URL`].
pub const API_URL: &str = match option_env!("RH_API_URL") {
    Some(url) => url,
    None => DEFAULT_API_URL,
};

/// The OTA manifest URL of this build: `RH_OTA_MANIFEST_URL` at build time, else [`DEFAULT_MANIFEST_URL`].
pub const MANIFEST_URL: &str = match option_env!("RH_OTA_MANIFEST_URL") {
    Some(url) => url,
    None => DEFAULT_MANIFEST_URL,
};
