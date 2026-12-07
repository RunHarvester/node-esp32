//! The `Screen` of a build without a display (feature `c3`): the ESP32-C3 has neither the T-Display's i80 panel
//! nor the PSRAM for its 108 KB frame buffer. The API is the screen's, so `main`, the portal and the pairing need no
//! second path; what a screen would show and the owner has to read (the pairing code, the setup network) goes to the
//! serial log instead. There are no buttons, so the long-press factory reset does not exist on this build.

#[cfg(feature = "dev-insecure")]
use std::time::Duration;

#[cfg(feature = "dev-insecure")]
use rh_fw_logic::model::Status;
use rh_fw_logic::supervisor::Shared;
use rh_fw_ui::view::{AccessPoint, DeviceInfo, Pairing};

#[derive(Clone)]
pub struct Screen;

impl Screen {
    pub fn start() -> Self {
        Self
    }

    pub fn step(&self, text: &str) {
        log::info!("step: {text}");
    }

    pub fn attach(&self, _node: Shared) {}

    pub fn set_pairing(&self, pairing: Option<Pairing>) {
        if let Some(Pairing { uri, user_code }) = pairing {
            log::info!("pairing: open {uri} and enter the code {user_code}");
        }
    }

    pub fn set_setup(&self, access_point: Option<AccessPoint>) {
        if let Some(AccessPoint { ssid, password }) = access_point {
            log::info!("setup network: join {ssid} (password {password}) and open http://192.168.71.1/");
        }
    }

    pub fn show_resetting(&self) {
        log::info!("resetting");
    }

    pub fn take_reset(&self) -> bool {
        false
    }

    pub fn set_device(&self, _device: DeviceInfo) {}

    #[cfg(feature = "dev-insecure")]
    pub fn set_dim_after(&self, _after: Option<Duration>) {}

    #[cfg(feature = "dev-insecure")]
    pub fn force_status(&self, _status: Option<Status>) {}
}
