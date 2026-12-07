//! Heap figures: the probe for the free-memory floor and the log lines the memory measurements read.

use std::time::Duration;

use esp_idf_svc::sys;
use rh_fw_logic::{
    memory::{Free, DEFAULT_FLOOR},
    supervisor::Shared,
    udp::UdpLimits,
};

const LOG_INTERVAL: Duration = Duration::from_secs(10);

pub fn free() -> Free {
    // SAFETY: plain heap statistics getters, no pointers involved.
    unsafe {
        Free {
            internal: sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL),
            psram: sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM),
        }
    }
}

fn total_psram() -> usize {
    // SAFETY: as above.
    unsafe { sys::heap_caps_get_total_size(sys::MALLOC_CAP_SPIRAM) }
}

/// A board or emulator without PSRAM has no PSRAM floor to keep; the figures show what is there.
pub fn floor() -> Free {
    let psram = total_psram();

    if psram == 0 {
        log::warn!("no PSRAM: the connection floor keeps internal RAM only");
    }

    Free {
        psram: if psram == 0 { 0 } else { DEFAULT_FLOOR.psram },
        ..DEFAULT_FLOOR
    }
}

/// The UDP limits of this chip; as for the connection floor, a board or emulator without PSRAM has none to keep.
pub fn udp_limits() -> UdpLimits {
    let limits = UdpLimits::BUILD;

    UdpLimits {
        min_free: Free {
            psram: if total_psram() == 0 { 0 } else { limits.min_free.psram },
            ..limits.min_free
        },
        ..limits
    }
}

pub fn log_udp(limits: &UdpLimits) {
    if limits.offered() {
        log::info!(
            "udp: up to {} associations of {} peers, {} packets/s; refused below internal {} B, PSRAM {} B free",
            limits.max_associations,
            limits.max_peers,
            limits.max_pps,
            limits.min_free.internal,
            limits.min_free.psram
        );
    } else {
        log::info!("udp: not offered on this chip, TCP only");
    }
}

pub fn log_boot(label: &str) {
    // SAFETY: as above.
    unsafe {
        log::info!(
            "MEM {label}: internal_free={} internal_total={} psram_free={} psram_total={}",
            sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL),
            sys::heap_caps_get_total_size(sys::MALLOC_CAP_INTERNAL),
            sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM),
            total_psram(),
        );
    }
}

/// The lowest free memory since boot (`heap_caps_get_minimum_free_size`), with the live connection count.
pub async fn log_forever(shared: Shared) {
    let mut interval = tokio::time::interval(LOG_INTERVAL);

    loop {
        interval.tick().await;

        // SAFETY: as above.
        unsafe {
            log::info!(
                "MEM run: connections={} internal_free={} internal_min={} psram_free={} psram_min={}",
                shared.traffic.active(),
                sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL),
                sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_INTERNAL),
                sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM),
                sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_SPIRAM),
            );
        }
    }
}
