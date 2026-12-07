//! Facts about the device for the service screen: network name and signal, free memory, why the chip last restarted.

use esp_idf_svc::sys;
use rh_fw_logic::store::{Store, NODE_ID};
use rh_fw_ui::view::DeviceInfo;

use crate::memory;

pub fn info(store: &impl Store, version: &str, reset_reason: &str) -> DeviceInfo {
    let free = memory::free();
    let (network, rssi, cellular) = link(store);

    DeviceInfo {
        version: version.to_owned(),
        node_id: store.get(NODE_ID).ok().flatten(),
        network,
        rssi,
        cellular,
        internal_free: free.internal,
        psram_free: free.psram,
        reset_reason: reset_reason.to_owned(),
        chip_temp: chip_temp(),
    }
}

/// Chip temperature in whole °C from the on-die sensor; `None` when its driver refused. The 20..100 °C range covers an
/// idle and a loaded chip alike; the driver states an error under 2 °C for it.
#[cfg(feature = "board")]
fn chip_temp() -> Option<i32> {
    use std::sync::OnceLock;

    // The handle as an address: a raw pointer is not `Sync`; the driver is installed once and never removed.
    static SENSOR: OnceLock<Option<usize>> = OnceLock::new();

    let handle = (*SENSOR.get_or_init(|| {
        let config = sys::temperature_sensor_config_t {
            range_min: 20,
            range_max: 100,
            clk_src: sys::soc_periph_temperature_sensor_clk_src_t_TEMPERATURE_SENSOR_CLK_SRC_DEFAULT,
            ..Default::default()
        };
        let mut handle: sys::temperature_sensor_handle_t = std::ptr::null_mut();

        // SAFETY: installs and enables the sensor once; the handle stays valid for the life of the program.
        let ready = unsafe {
            sys::temperature_sensor_install(&config, &mut handle) == sys::ESP_OK
                && sys::temperature_sensor_enable(handle) == sys::ESP_OK
        };

        if !ready {
            log::warn!("chip temperature sensor unavailable");
        }

        ready.then_some(handle as usize)
    }))? as sys::temperature_sensor_handle_t;
    let mut celsius = 0.0f32;

    // SAFETY: the handle is installed and enabled above.
    (unsafe { sys::temperature_sensor_get_celsius(handle, &mut celsius) } == sys::ESP_OK)
        .then(|| celsius.round() as i32)
}

#[cfg(feature = "qemu")]
fn chip_temp() -> Option<i32> {
    None
}

/// Network name, signal in dBm and whether the uplink is the LTE modem (its operator and `+CSQ` level).
fn link(store: &impl Store) -> (Option<String>, Option<i32>, bool) {
    #[cfg(all(feature = "board", feature = "lte"))]
    if rh_fw_logic::lte::Uplink::load(store) == rh_fw_logic::lte::Uplink::Lte {
        let reading = crate::lte::reading();

        return (
            Some(reading.operator.unwrap_or_else(|| "LTE".to_owned())),
            reading.dbm,
            true,
        );
    }

    (network(store), rssi(), false)
}

#[cfg(feature = "board")]
fn network(store: &impl Store) -> Option<String> {
    store.get(rh_fw_logic::store::WIFI_SSID).ok().flatten()
}

#[cfg(feature = "qemu")]
fn network(_: &impl Store) -> Option<String> {
    Some("Ethernet".to_owned())
}

/// Signal of the access point the station is on, in dBm.
#[cfg(feature = "board")]
fn rssi() -> Option<i32> {
    let mut record: sys::wifi_ap_record_t = unsafe { std::mem::zeroed() };

    // SAFETY: fills the record; fails (and leaves it) when the station is not connected.
    (unsafe { sys::esp_wifi_sta_get_ap_info(&mut record) } == sys::ESP_OK).then_some(i32::from(record.rssi))
}

#[cfg(feature = "qemu")]
fn rssi() -> Option<i32> {
    None
}

pub fn reset_reason() -> &'static str {
    // SAFETY: reads the reset reason register.
    match unsafe { sys::esp_reset_reason() } {
        sys::esp_reset_reason_t_ESP_RST_POWERON => "Power on",
        sys::esp_reset_reason_t_ESP_RST_EXT => "External",
        sys::esp_reset_reason_t_ESP_RST_SW => "Software",
        sys::esp_reset_reason_t_ESP_RST_PANIC => "Panic",
        sys::esp_reset_reason_t_ESP_RST_INT_WDT
        | sys::esp_reset_reason_t_ESP_RST_TASK_WDT
        | sys::esp_reset_reason_t_ESP_RST_WDT => "Watchdog",
        sys::esp_reset_reason_t_ESP_RST_DEEPSLEEP => "Deep sleep",
        sys::esp_reset_reason_t_ESP_RST_BROWNOUT => "Brownout",
        _ => "Unknown",
    }
}
