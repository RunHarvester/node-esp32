//! Secret and settings storage in NVS (the production profile encrypts the `nvs` partition, dev builds do not).

use std::sync::Mutex;

use esp_idf_svc::nvs::{EspNvs, EspNvsPartition, NvsDefault};
use rh_fw_logic::{store::Store, Error, Result};

pub struct NvsStore(Mutex<EspNvs<NvsDefault>>);

impl NvsStore {
    pub fn open(partition: EspNvsPartition<NvsDefault>, namespace: &str) -> anyhow::Result<Self> {
        Ok(Self(Mutex::new(EspNvs::new(partition, namespace, true)?)))
    }
}

fn store_error(error: impl std::fmt::Display) -> Error {
    Error::Store(error.to_string())
}

impl Store for NvsStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        let nvs = self.0.lock().unwrap();
        let Some(len) = nvs.str_len(key).map_err(store_error)? else {
            return Ok(None);
        };
        let mut buf = vec![0u8; len];

        Ok(nvs.get_str(key, &mut buf).map_err(store_error)?.map(str::to_owned))
    }

    /// `EspNvs::set_str` calls `nvs_commit` before it returns.
    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().set_str(key, value).map_err(store_error)
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.0.lock().unwrap().remove(key).map(drop).map_err(store_error)
    }

    /// Every key of the namespace (tokens, device key, Wi-Fi, settings, counters live in this one). A namespace erase
    /// stays inside the `nvs` partition: the `nvs_keys` partition of an encrypted product board is never touched.
    fn erase_all(&self) -> Result<()> {
        self.0.lock().unwrap().erase_all().map_err(store_error)
    }
}
