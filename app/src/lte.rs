//! The LTE uplink: an A7670E (Cat-1) on UART1 with RTS/CTS, PPP over it through lwIP's PPP netif
//! (`esp_idf_svc::netif::EspNetifDriver`; no esp_modem component, the AT chat is the few commands below).
//!
//! Wiring (T-Display-S3 header, none of these pins is used by the screen, the buttons, the console, the USB or the
//! PSRAM/flash; GPIO 3/45/46 are strapping pins and stay free of it): ESP TX = GPIO1 -> modem RXD, ESP RX = GPIO2 <-
//! modem TXD, ESP RTS = GPIO10 -> modem CTS, ESP CTS = GPIO11 <- modem RTS, PWRKEY = GPIO12 (open drain: low presses the
//! key, a released pin floats, so a 1.8 V PWRKEY input is never driven high). The details are in `README.md`.
//!
//! The modem starts at 115200 baud without flow control (or at the 3 Mbaud it remembered), is switched to 3 Mbaud with
//! `AT+IFC=2,2` (RTS/CTS on both sides), registers on the network, and `ATD*99#` turns the line into a PPP stream. From
//! then on a thread feeds what the UART receives into the netif and the netif's transmit callback writes to the UART.
//! The modem's AT channel is the same UART, so the signal is read now and then by leaving data mode for a moment
//! (`+++`, `AT+CSQ`, `ATO`); `README.md` says what that costs.
//!
//! The address of the link is followed through the IP events: a lost or changed address is announced to the supervisor
//! (`Shared::link`) and `keep_up` dials again.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, ensure, Context};
use esp_idf_svc::{
    eventloop::{EspSubscription, EspSystemEventLoop, System},
    hal::{
        delay::TickType,
        gpio::{Gpio1, Gpio10, Gpio11, Gpio12, Gpio2, Output, PinDriver},
        uart::{
            config::{Config, FlowControl},
            UartDriver, UART1,
        },
        units::Hertz,
    },
    handle::RawHandle,
    netif::{EspNetif, EspNetifDriver, IpEvent, NetifStack, PppConfiguration, PppEvent},
    sys::{self, esp},
};
use rh_fw_logic::{
    backoff::backoff_delay,
    lte::{self, AtEnd, IpWatch, LinkChange, LinkEvent, Registration, SIGNAL_REFRESH},
};
use tokio::sync::Notify;

/// 3 Mbaud: about 2 Mbit/s of payload. `AT+IPR` keeps it in the modem, so later starts find it there.
const BAUD_FAST: u32 = 3_000_000;
const BAUD_SLOW: u32 = 115_200;
/// Two ring buffers of the UART driver; the hardware FIFO is 128 bytes, RTS goes high at half of it (the interrupt can
/// be late while the flash is written).
const RING_BYTES: usize = 8192;
const RTS_THRESHOLD: u8 = 64;
/// Registration on the network after a cold start takes up to a minute.
const REGISTER_WITHIN: Duration = Duration::from_secs(90);
const PPP_UP_WITHIN: Duration = Duration::from_secs(40);
/// A modem that was off needs this long after the power key to answer.
const BOOT_WITHIN: Duration = Duration::from_secs(25);

/// What the screen shows of the link (the service screen and the bars).
#[derive(Debug, Clone, Default)]
pub struct Reading {
    pub operator: Option<String>,
    pub dbm: Option<i32>,
}

static READING: Mutex<Reading> = Mutex::new(Reading {
    operator: None,
    dbm: None,
});

pub fn reading() -> Reading {
    READING.lock().expect("reading lock").clone()
}

/// The modem and its PPP link; clones share them.
#[derive(Clone)]
pub struct Modem(Arc<Inner>);

struct Inner {
    uart: Arc<UartDriver<'static>>,
    ppp: Mutex<EspNetifDriver<'static, EspNetif>>,
    power_key: Mutex<PinDriver<'static, Output>>,
    state: Arc<State>,
    pump: Mutex<Option<Pump>>,
    /// One bring-up, signal reading or take-down at a time.
    busy: Mutex<()>,
    // Only held: dropping them ends the subscriptions (a Mutex because a subscription is not `Sync`).
    _events: Mutex<(EspSubscription<'static, System>, EspSubscription<'static, System>)>,
}

struct State {
    /// PPP bytes may go out: the line is in data mode (the transmit callback of the netif drops them otherwise; TCP
    /// sends them again).
    data_mode: AtomicBool,
    /// The PPP link and its address; changed only through `apply`.
    link: Mutex<IpWatch>,
    /// Told (`Shared::link`) at every change of the link's address.
    changed: Arc<Notify>,
    apn: Mutex<String>,
}

impl State {
    /// One place for every event that changes the link (address events, PPP status errors, our own take-down): the
    /// transitions are `rh_fw_logic::lte::IpWatch`'s, host-tested; the supervisor is told about each change.
    fn apply(&self, event: LinkEvent) {
        let change = self.link.lock().expect("link lock").apply(event);

        if change != LinkChange::Same {
            log::info!("LTE link: {change:?}");
            // The supervisor drops the tunnel at once and reconnects.
            self.changed.notify_one();
        }
    }
}

/// The ESP32-S3 pieces the modem needs: taken from the peripherals at start, put to use only when the owner chose LTE.
pub struct Parts {
    pub uart: UART1<'static>,
    pub tx: Gpio1<'static>,
    pub rx: Gpio2<'static>,
    pub rts: Gpio10<'static>,
    pub cts: Gpio11<'static>,
    pub power_key: Gpio12<'static>,
}

/// The modem is made on first use (`Slot::modem`), so a node on Wi-Fi never holds the UART buffers or the PPP netif.
pub struct Slot {
    parts: Option<Parts>,
    modem: Option<Modem>,
    sysloop: EspSystemEventLoop,
    link: Arc<Notify>,
}

impl Slot {
    pub fn new(parts: Parts, sysloop: EspSystemEventLoop, link: Arc<Notify>) -> Self {
        Self {
            parts: Some(parts),
            modem: None,
            sysloop,
            link,
        }
    }

    /// The modem, if it was made already.
    pub fn get(&self) -> Option<&Modem> {
        self.modem.as_ref()
    }

    pub fn modem(&mut self) -> anyhow::Result<&Modem> {
        if self.modem.is_none() {
            let parts = self
                .parts
                .take()
                .ok_or_else(|| anyhow!("the modem driver failed to start earlier; restart the node"))?;

            self.modem = Some(Modem::new(parts, self.sysloop.clone(), self.link.clone())?);
        }

        Ok(self.modem.as_ref().expect("made above"))
    }
}

/// The thread that moves received bytes into the netif.
struct Pump {
    stop: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    idle: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Modem {
    fn new(parts: Parts, sysloop: EspSystemEventLoop, link: Arc<Notify>) -> anyhow::Result<Self> {
        let Parts {
            uart,
            tx,
            rx,
            rts,
            cts,
            power_key,
        } = parts;

        // The pins of RTS/CTS are routed now; the flow control itself is switched on once the modem agreed to it.
        let config = Config::new()
            .baudrate(Hertz(BAUD_SLOW))
            .flow_control(FlowControl::None)
            .flow_control_rts_threshold(RTS_THRESHOLD)
            .rx_fifo_size(RING_BYTES)
            .tx_fifo_size(RING_BYTES);
        let uart = Arc::new(UartDriver::new(uart, tx, rx, Some(cts), Some(rts), &config)?);

        // Without hardware flow control the RTS pin has no defined level: hold it asserted (low) so the modem is not
        // told to wait while it is being switched to RTS/CTS.
        // SAFETY: plain driver call on the port this driver owns.
        esp!(unsafe { sys::uart_set_rts(uart.port(), 1) })?;

        let state = Arc::new(State {
            data_mode: AtomicBool::new(false),
            link: Mutex::new(IpWatch::default()),
            changed: link,
            apn: Mutex::new(String::new()),
        });

        let transmit = {
            let (uart, state) = (uart.clone(), state.clone());

            move |data: &[u8]| {
                if state.data_mode.load(Ordering::Acquire) {
                    uart.write(data).map(drop)
                } else {
                    Ok(())
                }
            }
        };
        let ppp = EspNetifDriver::new(
            EspNetif::new(NetifStack::Ppp)?,
            |netif| {
                netif.set_ppp_conf(&PppConfiguration {
                    phase_events_enabled: false,
                    // Any end of a session (dead peer, failed connect, close) is told here (`NETIF_PPP_STATUS`).
                    error_events_enabled: true,
                    ..Default::default()
                })
            },
            transmit,
        )?;

        let ppp_handle = ppp.netif().handle() as usize;
        // The address, and its loss: after a peer-ended session (`PPPERR_CONNECT`) the IDF posts only "address lost".
        let addresses = {
            let state = state.clone();

            sysloop.subscribe::<IpEvent, _>(move |event| {
                match event {
                    IpEvent::DhcpIpAssigned(assignment) if event.is_for_handle(ppp_handle as _) => {
                        state.apply(LinkEvent::GotIp(assignment.ip().octets()));
                    }
                    // The only news when the peer ends the session (`PPPERR_CONNECT`); whether it is still news now
                    // is `IpWatch`'s call, given whether the netif is up.
                    IpEvent::DhcpIpDeassigned(handle) if handle as usize == ppp_handle => {
                        // SAFETY: the handle is our PPP netif, which lives as long as the modem (for ever).
                        let netif_up = unsafe { sys::esp_netif_is_netif_up(handle) };

                        state.apply(LinkEvent::Deassigned { netif_up });
                    }
                    _ => {}
                }
            })?
        };
        // The end of the session: every PPP status but "no error" and the phase changes.
        let statuses = {
            let state = state.clone();

            sysloop.subscribe::<PppEvent, _>(move |event| {
                if !matches!(
                    event,
                    PppEvent::NoError
                        | PppEvent::Other(_)
                        | PppEvent::PhaseDead
                        | PppEvent::PhaseMaster
                        | PppEvent::PhaseHoldoff
                        | PppEvent::PhaseInitialize
                        | PppEvent::PhaseSerialConnection
                        | PppEvent::PhaseDormant
                        | PppEvent::PhaseEstablish
                        | PppEvent::PhaseAuthenticate
                        | PppEvent::PhaseCallback
                        | PppEvent::PhaseNetwork
                        | PppEvent::PhaseRunning
                        | PppEvent::PhaseTerminate
                        | PppEvent::PhaseDisconnect
                ) {
                    log::info!("LTE: PPP session ended ({event:?})");
                    state.apply(LinkEvent::Ended);
                }
            })?
        };

        // Open drain starts low, which would press the key: release it first.
        let mut power_key = PinDriver::output_od(power_key)?;

        power_key.set_high()?;

        Ok(Self(Arc::new(Inner {
            uart,
            ppp: Mutex::new(ppp),
            power_key: Mutex::new(power_key),
            state,
            pump: Mutex::new(None),
            busy: Mutex::new(()),
            _events: Mutex::new((addresses, statuses)),
        })))
    }

    pub fn has_ip(&self) -> bool {
        self.0.state.link.lock().expect("link lock").ip().is_some()
    }

    pub fn ip(&self) -> String {
        let ppp = self.0.ppp.lock().expect("ppp lock");

        ppp.netif()
            .get_ip_info()
            .map_or_else(|_| "?".to_owned(), |info| info.ip.to_string())
    }

    /// Dials again with the APN of the last bring-up (what the keeper does after a loss).
    fn reconnect(&self) -> anyhow::Result<()> {
        let apn = self.0.state.apn.lock().expect("apn lock").clone();

        self.bring_up(&apn)
    }

    /// Blocks (up to about two minutes) until the PPP link has an address: wakes the modem, registers on the network,
    /// dials. Whatever ran before is taken down first. The error says which step failed, for the portal and the log.
    pub fn bring_up(&self, apn: &str) -> anyhow::Result<()> {
        // The portal checks it too, but the text ends up in an AT command: the receiver checks what it is given.
        if !lte::valid_apn(apn) {
            bail!("the APN must be letters, digits, dots, dashes or underscores, at most 63");
        }

        let _busy = self.0.busy.lock().expect("busy lock");

        *self.0.state.apn.lock().expect("apn lock") = apn.to_owned();
        self.take_down();
        self.wake()
            .context("the modem does not answer (power, wiring, antenna?)")?;
        self.register(apn)?;
        self.dial()
    }

    /// Ends the PPP session and the pump; the line is not in data mode afterwards (the modem may still be: `wake`
    /// steps out of it).
    fn take_down(&self) {
        {
            let mut ppp = self.0.ppp.lock().expect("ppp lock");

            // The terminate request of the PPP close still goes out, so the line stays in data mode until here.
            if ppp.is_started().unwrap_or(false) {
                let _ = ppp.stop();
            }
        }

        self.0.state.data_mode.store(false, Ordering::Release);
        self.stop_pump();
        READING.lock().expect("reading lock").dbm = None;
        // The link is down from here, whatever the IDF reports and whenever: the keeper dials again, the supervisor
        // drops the tunnel.
        self.0.state.apply(LinkEvent::Ended);
    }

    fn stop_pump(&self) {
        if let Some(pump) = self.0.pump.lock().expect("pump lock").take() {
            pump.stop.store(true, Ordering::Release);
            let _ = pump.thread.join();
        }
    }

    fn start_pump(&self) -> anyhow::Result<()> {
        let (stop, pause, idle) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let modem = self.clone();
        let flags = (stop.clone(), pause.clone(), idle.clone());
        let thread = thread::Builder::new()
            .name("ppp-rx".into())
            .stack_size(6 * 1024)
            .spawn(move || {
                let (stop, pause, idle) = flags;
                let mut buffer = vec![0u8; 1536];

                while !stop.load(Ordering::Acquire) {
                    if pause.load(Ordering::Acquire) {
                        idle.store(true, Ordering::Release);
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }

                    idle.store(false, Ordering::Release);

                    // Wait for the first byte, then take whatever else is already there: no fixed batch latency.
                    match modem.0.uart.read(&mut buffer[..1], TickType::new_millis(100).ticks()) {
                        Ok(1) => {
                            let more = modem.0.uart.remaining_read().unwrap_or(0).min(buffer.len() - 1);
                            let more = modem.0.uart.read(&mut buffer[1..=more], 0).unwrap_or(0);

                            if let Err(error) = modem.0.ppp.lock().expect("ppp lock").rx(&buffer[..=more]) {
                                log::debug!("PPP input refused: {error}");
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            log::warn!("UART read failed: {error}");
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })?;

        *self.0.pump.lock().expect("pump lock") = Some(Pump {
            stop,
            pause,
            idle,
            thread,
        });

        Ok(())
    }

    // ---- the AT chat ----

    /// Sends `command` and reads until a final answer or `wait`. The text received is returned with how it ended.
    fn at(&self, command: &str, wait: Duration) -> anyhow::Result<(AtEnd, String)> {
        let uart = &self.0.uart;

        uart.clear_rx()?;
        uart.write(format!("{command}\r").as_bytes())?;

        self.read_answer(wait)
    }

    fn read_answer(&self, wait: Duration) -> anyhow::Result<(AtEnd, String)> {
        let started = Instant::now();
        let mut answer = lte::Answer::default();
        let mut buffer = [0u8; 128];

        loop {
            let read = self.0.uart.read(&mut buffer, TickType::new_millis(50).ticks())?;

            // A sliding window: PPP frames that piled up in the ring ahead of the answer are read past, not an error.
            if let Some(end) = answer.push(&buffer[..read]) {
                return Ok((end, answer.text()));
            }

            if started.elapsed() >= wait {
                bail!("no answer to the AT command in {} ms", wait.as_millis());
            }
        }
    }

    /// The command must end with `OK`; the text of the answer is returned.
    fn at_ok(&self, command: &str, wait: Duration) -> anyhow::Result<String> {
        match self.at(command, wait)? {
            (AtEnd::Ok, text) => Ok(text),
            (end, text) => bail!("{command}: {end:?} {}", text.trim()),
        }
    }

    fn answers(&self) -> bool {
        (0..3).any(|_| matches!(self.at("AT", Duration::from_millis(400)), Ok((AtEnd::Ok, _))))
    }

    fn set_baud(&self, baud: u32) -> anyhow::Result<()> {
        self.0.uart.change_baudrate(Hertz(baud))?;

        Ok(())
    }

    /// Pulls PWRKEY low for `hold` (the pin floats again afterwards).
    fn press_power_key(&self, hold: Duration) -> anyhow::Result<()> {
        let mut key = self.0.power_key.lock().expect("power key lock");

        key.set_low()?;
        thread::sleep(hold);
        key.set_high()?;

        Ok(())
    }

    /// The AT escape: a second of silence, `+++`, a second of silence.
    fn escape(&self) -> anyhow::Result<()> {
        thread::sleep(Duration::from_millis(1100));
        self.0.uart.write(b"+++")?;
        self.0.uart.wait_tx_done(TickType::new_millis(200).ticks())?;
        thread::sleep(Duration::from_millis(1100));

        Ok(())
    }

    /// Looks for the modem at either speed and does what it takes to make it answer: leave data mode, press the power key
    /// (it may be off), power it off and on (it may be stuck).
    fn find_modem(&self) -> bool {
        let both = || {
            [BAUD_FAST, BAUD_SLOW].into_iter().find(|baud| {
                let _ = self.set_baud(*baud);
                self.answers()
            })
        };

        if both().is_some() {
            return true;
        }

        // Maybe it is still in data mode (a reconnect after a lost link).
        for baud in [BAUD_FAST, BAUD_SLOW] {
            let _ = self.set_baud(baud);

            if self.escape().is_ok() && self.answers() {
                return true;
            }
        }

        // Off: one press switches it on. Stuck: more than 2.5 s switches it off, then one press on again.
        for (off_first, label) in [(false, "power key"), (true, "power cycle")] {
            log::info!("LTE modem: no answer, {label}");

            let started = Instant::now();
            let pressed = (|| {
                if off_first {
                    self.press_power_key(Duration::from_millis(3000))?;
                    thread::sleep(Duration::from_millis(3000));
                }

                self.press_power_key(Duration::from_millis(1000))
            })();

            if let Err(error) = pressed {
                log::warn!("LTE modem: the power key failed: {error}");
                return false;
            }

            while started.elapsed() < BOOT_WITHIN {
                if both().is_some() {
                    return true;
                }
            }
        }

        false
    }

    /// The modem answers, at 3 Mbaud with RTS/CTS on both sides.
    fn wake(&self) -> anyhow::Result<()> {
        if !self.find_modem() {
            bail!("no answer at either speed");
        }

        let _ = self.at("ATE0", Duration::from_secs(1));
        self.at_ok("AT+IFC=2,2", Duration::from_secs(2))?;

        if self.0.uart.baudrate()?.0 != BAUD_FAST {
            // The answer to this still comes at the old speed.
            self.at_ok(&format!("AT+IPR={BAUD_FAST}"), Duration::from_secs(2))?;
            thread::sleep(Duration::from_millis(200));
            self.set_baud(BAUD_FAST)?;
        }

        // SAFETY: plain driver call on the port this struct owns.
        esp!(unsafe {
            sys::uart_set_hw_flow_ctrl(
                self.0.uart.port(),
                sys::uart_hw_flowcontrol_t_UART_HW_FLOWCTRL_CTS_RTS,
                RTS_THRESHOLD,
            )
        })?;

        if !self.answers() {
            bail!("the modem is silent at {BAUD_FAST} baud with RTS/CTS (check the RTS/CTS wires)");
        }

        Ok(())
    }

    /// SIM, registration (up to 90 s), signal, operator and the APN.
    fn register(&self, apn: &str) -> anyhow::Result<()> {
        let started = Instant::now();

        loop {
            let sim = self.at_ok("AT+CPIN?", Duration::from_secs(5)).ok();

            match sim.as_deref().and_then(lte::parse_sim) {
                Some("READY") => break,
                // The SIM needs a few seconds after the power-up.
                _ if started.elapsed() < Duration::from_secs(15) => thread::sleep(Duration::from_secs(1)),
                state => bail!("the SIM is not ready ({})", state.unwrap_or("no SIM, or no answer")),
            }
        }

        // The operator as text.
        let _ = self.at("AT+COPS=3,0", Duration::from_secs(2));

        loop {
            let status = |command: &str, tag: &str| {
                self.at_ok(command, Duration::from_secs(3))
                    .ok()
                    .and_then(|text| lte::parse_registration(&text, tag))
            };
            // LTE first; a 2G registration (the A7670E falls back to GSM) counts as well.
            let lte_state = status("AT+CEREG?", "+CEREG:");
            let state = if lte_state.is_some_and(Registration::is_registered) {
                lte_state
            } else {
                status("AT+CREG?", "+CREG:")
                    .filter(|state| state.is_registered())
                    .or(lte_state)
            };

            match state {
                Some(state) if state.is_registered() => break,
                Some(Registration::Denied) => bail!("the network refused the registration"),
                _ if started.elapsed() >= REGISTER_WITHIN => bail!(
                    "not registered on a network within {} s (coverage?)",
                    REGISTER_WITHIN.as_secs()
                ),
                _ => thread::sleep(Duration::from_secs(2)),
            }
        }

        self.read_signal();

        if !apn.is_empty() {
            ensure!(lte::valid_apn(apn), "invalid APN");
            self.at_ok(&format!("AT+CGDCONT=1,\"IP\",\"{apn}\""), Duration::from_secs(3))?;
        }

        Ok(())
    }

    /// Updates what the screen shows; a failed read keeps the old values.
    fn read_signal(&self) {
        let signal = self
            .at_ok("AT+CSQ", Duration::from_secs(3))
            .ok()
            .and_then(|text| lte::parse_csq(&text))
            .map(lte::Signal::dbm);
        let operator = self
            .at_ok("AT+COPS?", Duration::from_secs(3))
            .ok()
            .and_then(|text| lte::parse_cops(&text));
        let mut reading = READING.lock().expect("reading lock");

        reading.dbm = signal;

        if operator.is_some() {
            reading.operator = operator;
        }

        log::info!(
            "LTE: operator {}, signal {}",
            reading.operator.as_deref().unwrap_or("?"),
            reading.dbm.map_or_else(|| "?".to_owned(), |dbm| format!("{dbm} dBm"))
        );
    }

    /// `ATD*99#`, then PPP over the line until the address arrives.
    fn dial(&self) -> anyhow::Result<()> {
        match self.at("ATD*99#", Duration::from_secs(20))? {
            (AtEnd::Connect, _) => {}
            (end, text) => bail!("the modem refused the data call: {end:?} {}", text.trim()),
        }

        self.0.state.data_mode.store(true, Ordering::Release);
        self.start_pump()?;
        self.0.ppp.lock().expect("ppp lock").start()?;

        let started = Instant::now();

        while !self.has_ip() {
            if started.elapsed() >= PPP_UP_WITHIN {
                self.take_down();
                bail!("PPP got no address within {} s", PPP_UP_WITHIN.as_secs());
            }

            thread::sleep(Duration::from_millis(100));
        }

        let ppp = self.0.ppp.lock().expect("ppp lock");

        // SAFETY: the handle belongs to the live netif guarded above.
        esp!(unsafe { sys::esp_netif_set_default_netif(ppp.netif().handle()) })?;

        // The operator's DNS comes with IPCP; without one nothing resolves, so fall back to a public resolver.
        if ppp.netif().get_dns().is_unspecified() {
            log::warn!("LTE: no DNS from the operator, using 1.1.1.1");
            // SAFETY: the netif is live; the structure is filled completely before the call.
            let mut dns: sys::esp_netif_dns_info_t = unsafe { std::mem::zeroed() };

            dns.ip.type_ = sys::ESP_IPADDR_TYPE_V4 as u8;
            dns.ip.u_addr.ip4.addr = u32::from_le_bytes([1, 1, 1, 1]);
            esp!(unsafe {
                sys::esp_netif_set_dns_info(
                    ppp.netif().handle(),
                    sys::esp_netif_dns_type_t_ESP_NETIF_DNS_MAIN,
                    &mut dns,
                )
            })?;
        }

        log::info!(
            "LTE: PPP up, address {}",
            ppp.netif()
                .get_ip_info()
                .map_or_else(|_| "?".to_owned(), |info| info.ip.to_string())
        );

        Ok(())
    }

    /// Steps out of data mode for a moment to read signal and operator, then back (`ATO`, the PPP session goes on). A
    /// failure takes the link down, which the keeper answers with a new dial.
    fn refresh_signal(&self) -> anyhow::Result<()> {
        let _busy = self.0.busy.lock().expect("busy lock");

        if !self.has_ip() {
            bail!("no PPP link");
        }

        let result = self.measure();

        if let Err(error) = &result {
            log::warn!("LTE: reading the signal failed ({error}), redialing");
            self.take_down();
        }

        result
    }

    fn measure(&self) -> anyhow::Result<()> {
        let pump_idle = || {
            self.0
                .pump
                .lock()
                .expect("pump lock")
                .as_ref()
                .map(|pump| (pump.pause.clone(), pump.idle.clone()))
        };
        let (pause, idle) = pump_idle().ok_or_else(|| anyhow!("no PPP pump"))?;

        // Packets in these seconds are dropped (TCP sends them again); the pump stops reading.
        self.0.state.data_mode.store(false, Ordering::Release);
        pause.store(true, Ordering::Release);

        let started = Instant::now();

        while !idle.load(Ordering::Acquire) {
            if started.elapsed() > Duration::from_millis(500) {
                bail!("the PPP pump did not pause");
            }

            thread::sleep(Duration::from_millis(5));
        }

        self.0.uart.clear_rx()?;
        self.escape()?;

        // The escape is answered with OK.
        match self.read_answer(Duration::from_secs(2))? {
            (AtEnd::Ok, _) => {}
            (end, _) => bail!("the escape was answered with {end:?}"),
        }

        self.read_signal();

        match self.at("ATO", Duration::from_secs(5))? {
            (AtEnd::Connect, _) => {}
            (end, _) => bail!("ATO: {end:?}"),
        }

        self.0.state.data_mode.store(true, Ordering::Release);
        pause.store(false, Ordering::Release);

        Ok(())
    }
}

/// Keeps the LTE link up: a lost link is dialed again with a growing pause, the signal is read every
/// `SIGNAL_REFRESH`. The new address makes the supervisor reconnect through `Shared::link`.
pub async fn keep_up(modem: Modem, jitter: fn() -> f64) {
    let mut failures = 0u32;
    let mut measured = Instant::now();

    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;

        if modem.has_ip() {
            failures = 0;

            if measured.elapsed() >= SIGNAL_REFRESH {
                measured = Instant::now();

                let reader = modem.clone();

                // Its failure took the link down (and said so in the log); the next turn dials again.
                let _ = tokio::task::spawn_blocking(move || reader.refresh_signal()).await;
            }

            continue;
        }

        failures += 1;
        log::warn!("LTE link is down, dialing again (attempt {failures})");

        let dialer = modem.clone();

        match tokio::task::spawn_blocking(move || dialer.reconnect()).await {
            Ok(Ok(())) => failures = 0,
            Ok(Err(error)) => {
                log::warn!("LTE: {error:#}");
                tokio::time::sleep(backoff_delay(failures, jitter())).await;
            }
            Err(error) => {
                log::warn!("LTE: the dial task failed: {error}");
                tokio::time::sleep(backoff_delay(failures, jitter())).await;
            }
        }
    }
}
