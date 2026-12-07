//! What the screen shows: the device facts the tunnel model does not hold, the scenes, and which scene follows from
//! the node status. Target hosts are not here and never will be: the model has none.

use core::time::Duration;

use rh_fw_logic::model::{Snapshot, Status};

/// How long "Access revoked" stays before the pairing screen takes over.
pub const REVOKED_SECS: u64 = 10;

/// Facts from the platform (the service screen and the Wi-Fi bars).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub version: String,
    pub node_id: Option<String>,
    /// Network name: the Wi-Fi SSID on the board, "Ethernet" in QEMU, the operator's name on LTE.
    pub network: Option<String>,
    /// Signal in dBm (Wi-Fi, or the modem's `+CSQ` on LTE); `None` when there is no radio link (QEMU) or no reading yet.
    pub rssi: Option<i32>,
    /// The uplink is the LTE modem: the bars use the cellular scale and the network row says "Operator".
    pub cellular: bool,
    pub internal_free: usize,
    pub psram_free: usize,
    pub reset_reason: String,
    /// Chip temperature in whole °C from the on-die sensor (header of the main and service screens); `None` in QEMU.
    pub chip_temp: Option<i32>,
}

/// The device flow: the page to open and the code to type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pairing {
    /// `verification_uri_complete`: the QR code.
    pub uri: String,
    pub user_code: String,
}

/// The setup access point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPoint {
    pub ssid: String,
    pub password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Home,
    Service,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Scene {
    /// Logo with a pulse (`phase` 0..1) and a line saying what the node is doing.
    Boot {
        phase: f32,
        step: String,
    },
    Main {
        snapshot: Snapshot,
        device: DeviceInfo,
    },
    Service {
        snapshot: Snapshot,
        device: DeviceInfo,
    },
    Revoked {
        left_secs: u64,
    },
    UpdateRequired,
    /// `None`: the device flow has not given a code yet.
    Pairing(Option<Pairing>),
    NoWifi(AccessPoint),
}

impl Scene {
    /// Short name for the serial log (`screen: main`); the QEMU runs wait for these lines.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Boot { .. } => "boot",
            Self::Main { .. } => "main",
            Self::Service { .. } => "service",
            Self::Revoked { .. } => "revoked",
            Self::UpdateRequired => "update-required",
            Self::Pairing(_) => "pairing",
            Self::NoWifi(_) => "no-wifi",
        }
    }

    /// Whether `other` would paint the same picture, so the screen can skip the frame. Clears what the screens round
    /// away or do not show: the uptime below a minute (`format_duration`) and the free memory outside the service page.
    pub fn shows_same(&self, other: &Scene) -> bool {
        self.visible() == other.visible()
    }

    fn visible(&self) -> Scene {
        let mut scene = self.clone();

        match &mut scene {
            Self::Main { snapshot, device } => {
                snapshot.uptime = Duration::from_secs(snapshot.uptime.as_secs() / 60 * 60);
                snapshot.last_shutdown = None;
                device.internal_free = 0;
                device.psram_free = 0;
            }
            Self::Service { snapshot, .. } => {
                snapshot.uptime = Duration::from_secs(snapshot.uptime.as_secs() / 60 * 60);
                snapshot.last_shutdown = None;
            }
            _ => {}
        }

        scene
    }
}

/// The scene of `page` for the node as it is. `revoked_for_secs` is how long the status has been "revoked".
pub fn scene_for(
    page: Page,
    snapshot: Snapshot,
    device: DeviceInfo,
    revoked_for_secs: u64,
    pairing: Option<Pairing>,
) -> Scene {
    if page == Page::Service {
        return Scene::Service { snapshot, device };
    }

    match snapshot.status {
        Status::Revoked if revoked_for_secs < REVOKED_SECS => Scene::Revoked {
            left_secs: REVOKED_SECS - revoked_for_secs,
        },
        Status::Revoked | Status::SignedOut => Scene::Pairing(pairing),
        Status::UpdateRequired => Scene::UpdateRequired,
        _ => Scene::Main { snapshot, device },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn main_scene(uptime_secs: u64, connections: usize, internal_free: usize) -> Scene {
        let Scene::Main {
            mut snapshot,
            mut device,
        } = crate::demo::gallery()
            .into_iter()
            .find_map(|shot| matches!(shot.scene, Scene::Main { .. }).then_some(shot.scene))
            .expect("a main scene in the gallery")
        else {
            unreachable!()
        };

        snapshot.uptime = Duration::from_millis(uptime_secs * 1000 + 123);
        snapshot.connections = connections;
        device.internal_free = internal_free;

        Scene::Main { snapshot, device }
    }

    #[test]
    fn only_what_the_screen_shows_forces_a_redraw() {
        let base = main_scene(3600, 3, 100_000);

        // Seconds of uptime and free memory are not on the main page.
        assert!(base.shows_same(&main_scene(3659, 3, 90_000)));
        // The next minute, another connection count: a new picture.
        assert!(!base.shows_same(&main_scene(3660, 3, 100_000)));
        assert!(!base.shows_same(&main_scene(3600, 4, 100_000)));

        // The service page shows the memory.
        let service = |free| match main_scene(3600, 3, free) {
            Scene::Main { snapshot, device } => Scene::Service { snapshot, device },
            _ => unreachable!(),
        };

        assert!(!service(100_000).shows_same(&service(90_000)));
        // The boot pulse moves every frame.
        let boot = |phase| Scene::Boot {
            phase,
            step: "x".to_owned(),
        };

        assert!(!boot(0.1).shows_same(&boot(0.2)));
    }
}
