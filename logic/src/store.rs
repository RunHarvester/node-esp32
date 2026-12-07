//! Persistent key-value storage behind a trait: NVS on the device, memory in host tests.

use std::{collections::HashMap, sync::Mutex};

use crate::{Error, Result};

pub const REFRESH_TOKEN: &str = "refresh_token";
pub const DEVICE_KEY: &str = "device_key";
pub const NODE_ID: &str = "node_id";
pub const NODE_NAME: &str = "node_name";
pub const WIFI_SSID: &str = "wifi_ssid";
pub const WIFI_PASS: &str = "wifi_pass";
pub const API_URL: &str = "api_url";
/// Password of the setup access point, kept until the setup is finished, so a restart shows the same one.
pub const AP_PASS: &str = "ap_pass";
/// Set when the portal form was accepted: Wi-Fi and limits are the owner's choice from then on.
pub const SETUP_DONE: &str = "setup_done";
/// `wifi` or `lte`: the network the node uses; absent = Wi-Fi.
pub const UPLINK: &str = "uplink";
/// Access point name of the LTE SIM (empty or absent = the SIM's own default).
pub const LTE_APN: &str = "lte_apn";
/// An OTA image that went back (the bootloader's rollback or the 10-minute trial): "<version> <unix time>".
pub const OTA_BAD_VERSION: &str = "ota_bad";
/// The version just installed by OTA and on trial until its first tunnel confirms it.
pub const OTA_TRY_VERSION: &str = "ota_try";
pub const LIMIT_MONTH_MB: &str = "lim_month_mb";
pub const LIMIT_RATE_KBPS: &str = "lim_rate_kbps";
/// Traffic counters (bytes) written by the tunnel later; same trait, no separate type.
pub const BYTES_MONTH: &str = "bytes_month";

pub trait Store {
    fn get(&self, key: &str) -> Result<Option<String>>;
    /// Durable when it returns: the NVS implementation commits before returning (the token rotation relies on that).
    fn set(&self, key: &str, value: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
    /// Everything stored (factory reset).
    fn erase_all(&self) -> Result<()>;

    fn get_u64(&self, key: &str) -> Result<Option<u64>> {
        Ok(self.get(key)?.and_then(|value| value.parse().ok()))
    }

    fn set_u64(&self, key: &str, value: u64) -> Result<()> {
        self.set(key, &value.to_string())
    }
}

/// Host-test store; `fail_writes` simulates a flash that refuses to commit.
#[derive(Default)]
pub struct MemoryStore {
    values: Mutex<HashMap<String, String>>,
    pub fail_writes: Mutex<bool>,
}

impl Store for MemoryStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.values.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        if *self.fail_writes.lock().unwrap() {
            return Err(Error::Store("write refused".into()));
        }

        self.values.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.values.lock().unwrap().remove(key);
        Ok(())
    }

    fn erase_all(&self) -> Result<()> {
        self.values.lock().unwrap().clear();
        Ok(())
    }
}

impl<S: Store + ?Sized> Store for std::sync::Arc<S> {
    fn get(&self, key: &str) -> Result<Option<String>> {
        (**self).get(key)
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        (**self).set(key, value)
    }

    fn delete(&self, key: &str) -> Result<()> {
        (**self).delete(key)
    }

    fn erase_all(&self) -> Result<()> {
        (**self).erase_all()
    }
}
