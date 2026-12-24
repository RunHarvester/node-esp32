//! Network bring-up: Wi-Fi on the board (the setup access point, then the station with the credentials from
//! NVS) or, with the `lte` feature and the owner's choice, the LTE modem (`lte.rs`); emulated `open_eth`
//! in QEMU.

use std::sync::Arc;

use esp_idf_svc::{
    eventloop::EspSystemEventLoop,
    hal::peripherals::Peripherals,
    nvs::{EspNvsPartition, NvsDefault},
};
use rh_fw_logic::store::Store;
use tokio::sync::Notify;

/// The setup access point's own address (and the DNS server it hands out: the portal answers every name).
#[cfg(feature = "board")]
const AP_IP: esp_idf_svc::ipv4::Ipv4Addr = esp_idf_svc::ipv4::Ipv4Addr::new(192, 168, 71, 1);

#[cfg(feature = "board")]
pub struct Net {
    wifi: esp_idf_svc::wifi::BlockingWifi<esp_idf_svc::wifi::EspWifi<'static>>,
    access_point: Option<esp_idf_svc::wifi::AccessPointConfiguration>,
    /// Made on first use: a node on Wi-Fi never creates the modem driver.
    #[cfg(feature = "lte")]
    lte: crate::lte::Slot,
}

#[cfg(feature = "qemu")]
pub struct Net {
    eth: esp_idf_svc::eth::BlockingEth<esp_idf_svc::eth::EspEth<'static, esp_idf_svc::eth::OpenEth>>,
}

#[cfg(feature = "board")]
impl Net {
    /// `link` is told when the address of the LTE link changes; the Wi-Fi does not use it.
    pub fn new(
        peripherals: Peripherals,
        sysloop: EspSystemEventLoop,
        nvs: EspNvsPartition<NvsDefault>,
        link: Arc<Notify>,
    ) -> anyhow::Result<Self> {
        use esp_idf_svc::{
            ipv4::{Configuration, RouterConfiguration},
            netif::{EspNetif, NetifConfiguration, NetifStack},
            wifi::{BlockingWifi, EspWifi, WifiDriver},
        };

        // The setup network's DHCP offers the node itself as the DNS server (the default offers 8.8.8.8), or the
        // phone would never ask the captive-portal DNS.
        let access_point = EspNetif::new_with_conf(&NetifConfiguration {
            ip_configuration: Some(Configuration::Router(RouterConfiguration {
                dns: Some(AP_IP),
                secondary_dns: None,
                ..Default::default()
            })),
            ..NetifConfiguration::wifi_default_router()
        })?;
        let driver = WifiDriver::new(peripherals.modem, sysloop.clone(), Some(nvs))?;

        // Keep the driver's configuration in RAM: the setup network's password must not end up in the driver's NVS
        // namespace (the node keeps the owner's Wi-Fi in its own store).
        esp_idf_svc::sys::esp!(unsafe {
            esp_idf_svc::sys::esp_wifi_set_storage(esp_idf_svc::sys::wifi_storage_t_WIFI_STORAGE_RAM)
        })?;
        let wifi = EspWifi::wrap_all(driver, EspNetif::new(NetifStack::Sta)?, access_point)?;

        // The modem's UART1 and four more pins, none of them the screen's, the buttons' or the console's.
        #[cfg(feature = "lte")]
        let lte = {
            let pins = peripherals.pins;

            crate::lte::Slot::new(
                crate::lte::Parts {
                    uart: peripherals.uart1,
                    tx: pins.gpio1,
                    rx: pins.gpio2,
                    rts: pins.gpio10,
                    cts: pins.gpio11,
                    power_key: pins.gpio12,
                },
                sysloop.clone(),
                link,
            )
        };
        #[cfg(not(feature = "lte"))]
        drop(link);

        Ok(Self {
            wifi: BlockingWifi::wrap(wifi, sysloop)?,
            access_point: None,
            #[cfg(feature = "lte")]
            lte,
        })
    }

    /// Starts the radio (station mode, nothing to join yet): from then on `esp_random` is a true random source.
    pub fn start_radio(&mut self) -> anyhow::Result<()> {
        use esp_idf_svc::wifi::{ClientConfiguration, Configuration};

        self.wifi
            .set_configuration(&Configuration::Client(ClientConfiguration::default()))?;
        self.wifi.start()?;

        Ok(())
    }

    /// The WPA2 setup network, with the station kept free for scans and for trying the owner's network. Returns
    /// the address the portal answers on.
    pub fn start_access_point(&mut self, ssid: &str, password: &str) -> anyhow::Result<[u8; 4]> {
        use esp_idf_svc::wifi::{AccessPointConfiguration, AuthMethod, ClientConfiguration, Configuration};

        let access_point = AccessPointConfiguration {
            ssid: ssid
                .try_into()
                .map_err(|_| anyhow::anyhow!("access point name too long"))?,
            password: password
                .try_into()
                .map_err(|_| anyhow::anyhow!("access point password too long"))?,
            auth_method: AuthMethod::WPA2Personal,
            max_connections: 4,
            ..Default::default()
        };

        self.wifi.set_configuration(&Configuration::Mixed(
            ClientConfiguration::default(),
            access_point.clone(),
        ))?;
        self.access_point = Some(access_point);

        if !self.wifi.is_started()? {
            self.wifi.start()?;
        }

        Ok(AP_IP.octets())
    }

    /// Network names around, strongest first, without duplicates (blocks for a couple of seconds).
    pub fn scan(&mut self) -> Vec<String> {
        let mut found = self.wifi.scan().unwrap_or_default();

        found.sort_by_key(|network| std::cmp::Reverse(network.signal_strength));

        let mut names: Vec<String> = Vec::new();

        for network in found {
            let name = network.ssid.to_string();

            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }

        names
    }

    /// Joins the owner's network while the setup network stays up; the reason, in words for the portal, if it fails
    /// (a wrong password is the usual one).
    pub fn try_join(&mut self, ssid: &str, password: &str) -> Result<(), String> {
        use esp_idf_svc::wifi::{AuthMethod, ClientConfiguration, Configuration};

        let client = ClientConfiguration {
            ssid: ssid
                .try_into()
                .map_err(|_| "The network name is too long.".to_owned())?,
            password: password
                .try_into()
                .map_err(|_| "The password is too long.".to_owned())?,
            auth_method: if password.is_empty() {
                AuthMethod::None
            } else {
                AuthMethod::WPA2Personal
            },
            ..Default::default()
        };
        let configuration = match &self.access_point {
            Some(access_point) => Configuration::Mixed(client, access_point.clone()),
            None => Configuration::Client(client),
        };
        let joined = self
            .wifi
            .set_configuration(&configuration)
            .and_then(|()| self.wifi.connect())
            .and_then(|()| self.wifi.wait_netif_up());

        joined.map_err(|error| {
            log::warn!("joining {ssid} failed: {error}");
            let _ = self.wifi.disconnect();
            "Could not join that network. Check the name and the password, and that it is in range.".to_owned()
        })
    }

    /// Blocks until the network the owner chose has an IP (Wi-Fi or LTE, never both, no switching). Credentials
    /// are read again on every call.
    pub fn connect(&mut self, store: &impl Store) -> anyhow::Result<()> {
        use esp_idf_svc::{
            sys::{esp, esp_wifi_set_ps, wifi_ps_type_t_WIFI_PS_NONE},
            wifi::{AuthMethod, ClientConfiguration, Configuration},
        };
        use rh_fw_logic::{
            lte::Uplink,
            store::{WIFI_PASS, WIFI_SSID},
        };

        if Uplink::load(store) == Uplink::Lte {
            #[cfg(feature = "lte")]
            return self.connect_lte(store);
            #[cfg(not(feature = "lte"))]
            anyhow::bail!("the node is set up for LTE but this firmware was built without it");
        }

        let ssid = store
            .get(WIFI_SSID)?
            .ok_or_else(|| anyhow::anyhow!("no Wi-Fi configured"))?;
        let password = store.get(WIFI_PASS)?.unwrap_or_default();

        self.wifi
            .set_configuration(&Configuration::Client(ClientConfiguration {
                ssid: ssid.as_str().try_into().map_err(|_| anyhow::anyhow!("SSID too long"))?,
                password: password
                    .as_str()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("Wi-Fi password too long"))?,
                auth_method: if password.is_empty() {
                    AuthMethod::None
                } else {
                    AuthMethod::WPA2Personal
                },
                ..Default::default()
            }))?;

        if !self.wifi.is_started()? {
            self.wifi.start()?;
        }

        // No modem sleep, it adds hundreds of milliseconds to every packet.
        esp!(unsafe { esp_wifi_set_ps(wifi_ps_type_t_WIFI_PS_NONE) })?;
        self.wifi.connect()?;
        self.wifi.wait_netif_up()?;

        Ok(())
    }

    /// Whether the network [`Self::connect`] brought up is still there.
    pub fn is_up(&self) -> bool {
        #[cfg(feature = "lte")]
        if self.lte.get().is_some_and(|modem| modem.has_ip()) {
            return true;
        }

        self.wifi.is_up().unwrap_or(false)
    }

    pub fn ip(&self) -> anyhow::Result<String> {
        #[cfg(feature = "lte")]
        if let Some(modem) = self.lte.get().filter(|modem| modem.has_ip()) {
            return Ok(modem.ip());
        }

        Ok(self.wifi.wifi().sta_netif().get_ip_info()?.ip.to_string())
    }

    /// The LTE modem as the uplink: the setup access point (if it is up) goes away, the Wi-Fi radio stays off. The
    /// portal's own try may have brought the link up already.
    #[cfg(feature = "lte")]
    fn connect_lte(&mut self, store: &impl Store) -> anyhow::Result<()> {
        if self.wifi.is_started()? {
            self.wifi.stop()?;
        }

        let modem = self.lte.modem()?;

        if modem.has_ip() {
            return Ok(());
        }

        let apn = store.get(rh_fw_logic::store::LTE_APN)?.unwrap_or_default();

        modem.bring_up(&apn)
    }

    /// Setup, LTE chosen in the portal: the modem comes up (it may take a minute and a half) or the owner reads why not.
    #[cfg(feature = "lte")]
    pub fn try_lte(&mut self, apn: &str) -> Result<(), String> {
        let up = self.lte.modem().and_then(|modem| modem.bring_up(apn));

        up.map_err(|error| {
            log::warn!("LTE modem did not come up: {error:#}");
            format!("The LTE modem did not come up: {error:#}. Check the SIM, the antenna and the wiring.")
        })
    }

    #[cfg(not(feature = "lte"))]
    pub fn try_lte(&mut self, _apn: &str) -> Result<(), String> {
        Err("This firmware was built without LTE support.".to_owned())
    }

    /// What keeps the chosen network up while the node runs.
    pub fn keeper(&self, store: &impl Store) -> Keeper {
        #[cfg(feature = "lte")]
        if let Some(modem) = self
            .lte
            .get()
            .filter(|_| rh_fw_logic::lte::Uplink::load(store) == rh_fw_logic::lte::Uplink::Lte)
        {
            return Keeper::Lte(modem.clone());
        }

        let _ = store;

        Keeper::Wifi
    }
}

#[cfg(feature = "qemu")]
impl Net {
    pub fn new(
        peripherals: Peripherals,
        sysloop: EspSystemEventLoop,
        _nvs: EspNvsPartition<NvsDefault>,
        _link: Arc<Notify>,
    ) -> anyhow::Result<Self> {
        use esp_idf_svc::eth::{BlockingEth, EspEth, EthConfiguration, EthDriver};

        let driver = EthDriver::new_openeth(peripherals.mac, &EthConfiguration::new(), sysloop.clone())?;

        Ok(Self {
            eth: BlockingEth::wrap(EspEth::wrap(driver)?, sysloop)?,
        })
    }

    pub fn start_radio(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// There is no setup network in QEMU: the portal is served on the emulated Ethernet (port-forwarded by the host).
    pub fn start_access_point(&mut self, _ssid: &str, _password: &str) -> anyhow::Result<[u8; 4]> {
        self.connect(&rh_fw_logic::store::MemoryStore::default())?;

        Ok(self.eth.eth().netif().get_ip_info()?.ip.octets())
    }

    pub fn scan(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// The network is the Ethernet that is already up; the Wi-Fi fields of the portal are ignored.
    pub fn try_join(&mut self, _ssid: &str, _password: &str) -> Result<(), String> {
        Ok(())
    }

    pub fn connect(&mut self, _store: &impl Store) -> anyhow::Result<()> {
        if !self.eth.is_started()? {
            self.eth.start()?;
        }

        self.eth.wait_netif_up()?;

        Ok(())
    }

    pub fn is_up(&self) -> bool {
        self.eth.is_up().unwrap_or(false)
    }

    pub fn ip(&self) -> anyhow::Result<String> {
        Ok(self.eth.eth().netif().get_ip_info()?.ip.to_string())
    }

    /// There is no modem in QEMU: the emulator's Ethernet is the only uplink.
    pub fn try_lte(&mut self, _apn: &str) -> Result<(), String> {
        Err("There is no LTE modem in the emulator.".to_owned())
    }

    pub fn keeper(&self, _store: &impl Store) -> Keeper {
        Keeper::Ethernet
    }
}

/// What keeps the chosen network up (see [`keep_link_up`]).
pub enum Keeper {
    #[cfg(feature = "board")]
    Wifi,
    #[cfg(all(feature = "board", feature = "lte"))]
    Lte(crate::lte::Modem),
    #[cfg(feature = "qemu")]
    Ethernet,
}

/// A network that went away comes back by itself, with a growing pause between attempts (the tunnel
/// reconnects on its own once the network is there).
pub async fn keep_link_up(keeper: Keeper, jitter: fn() -> f64) {
    match keeper {
        #[cfg(feature = "board")]
        Keeper::Wifi => keep_wifi_up(jitter).await,
        #[cfg(all(feature = "board", feature = "lte"))]
        Keeper::Lte(modem) => crate::lte::keep_up(modem, jitter).await,
        #[cfg(feature = "qemu")]
        Keeper::Ethernet => {
            let _ = jitter;
            std::future::pending::<()>().await
        }
    }
}

#[cfg(feature = "board")]
async fn keep_wifi_up(jitter: fn() -> f64) {
    use esp_idf_svc::sys;

    let mut failures = 0u32;

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        let mut record: sys::wifi_ap_record_t = unsafe { std::mem::zeroed() };

        // SAFETY: fills the record; fails when the station is not connected.
        if unsafe { sys::esp_wifi_sta_get_ap_info(&mut record) } == sys::ESP_OK {
            failures = 0;
            continue;
        }

        failures += 1;
        log::warn!("Wi-Fi is down, reconnecting (attempt {failures})");
        // SAFETY: asks the driver to connect with the stored configuration; the answer comes as an event.
        unsafe { sys::esp_wifi_connect() };
        tokio::time::sleep(rh_fw_logic::backoff::backoff_delay(failures, jitter())).await;
    }
}
