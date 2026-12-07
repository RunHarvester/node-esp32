//! Sample scenes of every screen, for the PNG preview and the render test. Made-up numbers; no hosts anywhere.

use std::time::Duration;

use rh_fw_logic::{
    exit_ip::ExitAddress,
    model::{PauseReason, Snapshot, Status, HISTORY_SECS},
};

use crate::view::{AccessPoint, DeviceInfo, Pairing, Scene};

pub struct Shot {
    pub name: &'static str,
    pub scene: Scene,
    /// Backlight percent the panel would have (below 100: the dimmed screen).
    pub backlight_percent: u32,
}

pub fn snapshot(status: Status) -> Snapshot {
    // About 12 Mbit/s down with swells, a thin upload.
    let wave = |phase: f32, scale: f32| -> Vec<u64> {
        (0..HISTORY_SECS)
            .map(|i| ((((i as f32 + phase) / 6.0).sin() * 0.5 + 0.55) * scale) as u64)
            .collect()
    };
    let (history_down, history_up) = (wave(0.0, 1_900_000.0), wave(9.0, 420_000.0));
    let live = status == Status::Online;

    Snapshot {
        status,
        exit: Some(ExitAddress {
            ip: "203.0.113.7".to_owned(),
            country: Some("HU".to_owned()),
        }),
        speed_down: if live { *history_down.last().unwrap() } else { 0 },
        speed_up: if live { *history_up.last().unwrap() } else { 0 },
        history_down: if live { history_down } else { Vec::new() },
        history_up: if live { history_up } else { Vec::new() },
        connections: if live { 7 } else { 0 },
        max_connections: 16,
        today_bytes: 1_240_000_000,
        month_bytes: 14_300_000_000,
        month_limit_bytes: Some(50_000_000_000),
        uptime: Duration::from_secs(2 * 3600 + 14 * 60),
        last_shutdown: None,
    }
}

pub fn device() -> DeviceInfo {
    DeviceInfo {
        version: "0.1.0".to_owned(),
        node_id: Some("4f9c2d1e-83b7-4a60-9d15-0c7e5b2a91f3".to_owned()),
        network: Some("Home-5G".to_owned()),
        rssi: Some(-58),
        cellular: false,
        internal_free: 118_000,
        psram_free: 6_900_000,
        reset_reason: "Power on".to_owned(),
        chip_temp: Some(47),
    }
}

/// The node on the LTE modem: the operator instead of the SSID, the level from `+CSQ` (CSQ 17 = -79 dBm).
pub fn device_lte() -> DeviceInfo {
    DeviceInfo {
        network: Some("Beeline".to_owned()),
        rssi: Some(-79),
        cellular: true,
        ..device()
    }
}

pub fn pairing() -> Pairing {
    Pairing {
        uri: "https://runharvester.com/device?user_code=BCDF-GHJK".to_owned(),
        user_code: "BCDF-GHJK".to_owned(),
    }
}

pub fn access_point() -> AccessPoint {
    AccessPoint {
        ssid: "RunHarvester-3FA2".to_owned(),
        password: "R8kq2mXwT4".to_owned(),
    }
}

pub fn gallery() -> Vec<Shot> {
    let main = |status: Status| Scene::Main {
        snapshot: snapshot(status),
        device: device(),
    };
    let shot = |name, scene, backlight_percent| Shot {
        name,
        scene,
        backlight_percent,
    };

    // The longest texts the rows can get: an IPv6 exit address and a 999 GB limit used up to 999 GB.
    let widest = || {
        let mut snapshot = snapshot(Status::Online);

        snapshot.exit = Some(ExitAddress {
            ip: "2a02:ab88:1234:5678:9abc:def0:1234:5678".to_owned(),
            country: Some("HU".to_owned()),
        });
        snapshot.month_bytes = 999_000_000_000;
        snapshot.month_limit_bytes = Some(999_000_000_000);
        snapshot.today_bytes = 999_000_000_000;
        snapshot.speed_down = 124_900_000;
        snapshot.speed_up = 124_900_000;
        snapshot.uptime = Duration::from_secs(99 * 86_400);

        Scene::Main {
            snapshot,
            device: device(),
        }
    };

    vec![
        shot(
            "01-boot-a",
            Scene::Boot {
                phase: 0.05,
                step: "Connecting to Wi-Fi".to_owned(),
            },
            100,
        ),
        shot(
            "02-boot-b",
            Scene::Boot {
                phase: 0.55,
                step: "Connecting to Wi-Fi".to_owned(),
            },
            100,
        ),
        shot("03-main-online", main(Status::Online), 100),
        shot("04-main-connecting", main(Status::Connecting), 100),
        shot("05-main-paused", main(Status::Paused(PauseReason::Manual)), 100),
        shot(
            "06-main-traffic-limit",
            main(Status::Paused(PauseReason::TrafficLimit {
                resume_at_unix: 1_798_761_600,
            })),
            100,
        ),
        shot(
            "07-main-gateway-unreachable",
            main(Status::GatewayUnreachable {
                attempt: 3,
                retry_in: Duration::from_secs(12),
            }),
            100,
        ),
        shot(
            "08-service",
            Scene::Service {
                snapshot: snapshot(Status::Online),
                device: device(),
            },
            100,
        ),
        shot("09-revoked", Scene::Revoked { left_secs: 7 }, 100),
        shot("10-update-required", Scene::UpdateRequired, 100),
        shot("11-pairing", Scene::Pairing(Some(pairing())), 100),
        shot("12-no-wifi", Scene::NoWifi(access_point()), 100),
        shot("13-main-dim", main(Status::Online), crate::input::DIM_PERCENT),
        shot("14-main-widest-values", widest(), 100),
        shot(
            "15-main-lte",
            Scene::Main {
                snapshot: snapshot(Status::Online),
                device: device_lte(),
            },
            100,
        ),
        shot(
            "16-service-lte",
            Scene::Service {
                snapshot: snapshot(Status::Online),
                device: device_lte(),
            },
            100,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gfx::Frame, screens};

    #[test]
    fn every_screen_renders_and_none_is_blank() {
        let blank = Frame::new().pixels().to_vec();

        for shot in gallery() {
            let mut frame = Frame::new();

            screens::draw(&mut frame, &shot.scene);

            assert_ne!(frame.pixels(), &blank[..], "{} drew nothing", shot.name);
        }
    }
}
