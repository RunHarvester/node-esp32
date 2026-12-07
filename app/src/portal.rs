//! The first-start setup: the setup network (board), the captive portal and what the owner
//! types in it. The order of events (wrong password, what is stored) is `rh_fw_logic::setup`; this file is the HTTP
//! server, the DNS answers of the captive portal and the radio calls behind its `Device`.
//!
//! The board raises a WPA2 access point `RunHarvester-XXXX` (password on the screen, QR to join), answers every DNS
//! name with its own address and serves the page on port 80. QEMU has no radio: the same page is served on the
//! emulated Ethernet (the host forwards a port to it) and the Wi-Fi fields are ignored.

use std::{
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError},
        Arc, Mutex,
    },
    time::Duration,
};

use esp_idf_svc::{
    http::{
        server::{Configuration, EspHttpConnection, EspHttpServer, Request},
        Method,
    },
    io::Write,
    sys,
};
use rh_fw_logic::{
    lte::Uplink,
    portal::{self, Form, Stage, Typed},
    setup::{self, Device},
    store::Store,
};
use rh_fw_ui::view::AccessPoint;

use crate::{net::Net, screen::Screen};

/// The portal asks for the Wi-Fi network only where the node has a radio.
const WIFI: bool = cfg!(feature = "board");
/// ... and offers the LTE modem only in a firmware that has the driver.
const LTE: bool = cfg!(all(feature = "board", feature = "lte"));
/// A form is a few hundred bytes; anything bigger is not ours.
const MAX_BODY: usize = 2048;
/// How long the page says "connected" before the setup network goes away.
const FAREWELL: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_millis(100);

struct Page {
    stage: Stage,
    networks: Vec<String>,
    /// What was typed last (never the password), so a retry after an error needs only the password again.
    last: Typed,
    rescan: bool,
}

type SharedPage = Arc<Mutex<Page>>;

/// The HTTP server of the portal; stops when dropped.
struct Server {
    _http: EspHttpServer<'static>,
    page: SharedPage,
    forms: Receiver<Form>,
}

impl Server {
    fn start(home: [u8; 4], networks: Vec<String>) -> anyhow::Result<Self> {
        let page = Arc::new(Mutex::new(Page {
            stage: Stage::Form { error: None },
            networks,
            last: Typed::initial(),
            rescan: false,
        }));
        let (submit, forms) = mpsc::channel();
        let mut http = EspHttpServer::new(&Configuration {
            uri_match_wildcard: true,
            ..Default::default()
        })?;
        let shown = page.clone();

        http.fn_handler("/", Method::Get, move |request| -> anyhow::Result<()> {
            let html = {
                let mut page = shown.lock().expect("page lock");

                page.rescan |= request.uri().contains("rescan=1");
                portal::page(&page.stage, &page.networks, WIFI, LTE, &page.last)
            };

            send_html(request, &html)
        })?;

        let posted = page.clone();

        http.fn_handler("/save", Method::Post, move |mut request| -> anyhow::Result<()> {
            let mut body = Vec::new();
            let mut chunk = [0u8; 256];

            loop {
                let read = request.read(&mut chunk)?;

                if read == 0 {
                    break;
                }

                body.extend_from_slice(&chunk[..read]);

                if body.len() > MAX_BODY {
                    request.into_status_response(413)?.write_all(b"Too large")?;
                    return Ok(());
                }
            }

            let body = String::from_utf8_lossy(&body);
            let parsed = portal::parse_form(&body, WIFI, LTE);
            let html = {
                let mut page = posted.lock().expect("page lock");

                // A second submit while the first is being tried changes nothing.
                if matches!(page.stage, Stage::Form { .. }) {
                    page.last = Typed::from_body(&body);

                    match parsed {
                        Ok(form) => {
                            page.stage = Stage::Connecting;
                            let _ = submit.send(form);
                        }
                        Err(error) => page.stage = Stage::Form { error: Some(error) },
                    }
                }

                portal::page(&page.stage, &page.networks, WIFI, LTE, &page.last)
            };

            send_html(request, &html)
        })?;

        // Phones probe fixed addresses to find out whether a network has a captive portal (`/generate_204`,
        // `/hotspot-detect.html`, ...) and, with the DNS above, any other name lands here too: all of it goes home.
        let location = format!("http://{}.{}.{}.{}/", home[0], home[1], home[2], home[3]);

        http.fn_handler("/*", Method::Get, move |request| -> anyhow::Result<()> {
            request.into_response(302, Some("Found"), &[("Location", location.as_str())])?;
            Ok(())
        })?;

        Ok(Self {
            _http: http,
            page,
            forms,
        })
    }

    fn set_stage(&self, stage: Stage) {
        self.page.lock().expect("page lock").stage = stage;
    }
}

fn send_html(request: Request<&mut EspHttpConnection<'_>>, html: &str) -> anyhow::Result<()> {
    request
        .into_response(
            200,
            None,
            &[
                ("Content-Type", "text/html; charset=utf-8"),
                ("Cache-Control", "no-store"),
            ],
        )?
        .write_all(html.as_bytes())?;

    Ok(())
}

/// Answers every DNS question with the node's address while the setup network is up; stops when dropped.
#[cfg(feature = "board")]
// The field is only held: its drop is the stop signal of the thread.
struct Dns(#[allow(dead_code)] mpsc::Sender<()>);

#[cfg(feature = "board")]
impl Dns {
    fn start(ip: [u8; 4]) -> anyhow::Result<Self> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:53")?;
        let (stop, stopped) = mpsc::channel::<()>();

        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        std::thread::Builder::new()
            .name("dns".into())
            .stack_size(6144)
            .spawn(move || {
                let mut query = [0u8; 512];

                // The sender is dropped with `Dns`: that is the stop.
                while !matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                    if let Ok((len, from)) = socket.recv_from(&mut query) {
                        if let Some(reply) = portal::dns_reply(&query[..len], ip) {
                            let _ = socket.send_to(&reply, from);
                        }
                    }
                }
            })?;

        Ok(Self(stop))
    }
}

/// What `setup::run` asks of the platform.
struct SetupDevice<'a> {
    net: &'a mut Net,
    server: Server,
    /// Called while waiting: the serial console, the factory-reset gesture.
    idle: &'a mut dyn FnMut(),
}

impl Device for SetupDevice<'_> {
    fn wait_form(&mut self, error: Option<&str>) -> Form {
        self.server.set_stage(Stage::Form {
            error: error.map(str::to_owned),
        });

        loop {
            match self.server.forms.recv_timeout(POLL) {
                Ok(form) => return form,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
            }

            (self.idle)();

            let rescan = std::mem::take(&mut self.server.page.lock().expect("page lock").rescan);

            if rescan {
                let networks = self.net.scan();

                self.server.page.lock().expect("page lock").networks = networks;
            }
        }
    }

    fn join(&mut self, form: &Form) -> Result<(), String> {
        log::info!("setup: form accepted, trying the network ({})", form.uplink.as_str());

        match form.uplink {
            Uplink::Wifi => self.net.try_join(&form.ssid, &form.password),
            Uplink::Lte => self.net.try_lte(&form.apn),
        }
    }

    fn done(&mut self) {
        self.server.set_stage(Stage::Done);
        std::thread::sleep(FAREWELL);
    }
}

/// The access point password is a secret, so it needs real entropy: `esp_random` is only pseudo-random until the Wi-Fi
/// radio runs (ESP-IDF "Random Number Generation"), which is why `run` starts the radio before the password is made.
/// QEMU has no radio: there the password guards nothing.
fn random() -> u32 {
    // SAFETY: plain hardware RNG read.
    unsafe { sys::esp_random() }
}

/// Runs the setup to the end: returns once the owner's network works and its settings are stored. `idle` is called
/// about ten times a second while the portal waits.
pub fn run(
    net: &mut Net,
    store: &impl Store,
    screen: &Screen,
    mac: [u8; 6],
    idle: &mut dyn FnMut(),
) -> anyhow::Result<()> {
    // The radio first: the password below is drawn from its noise.
    net.start_radio()?;

    let (ssid, password) = setup::access_point(store, mac, random)?;
    let home = net.start_access_point(&ssid, &password)?;
    let networks = net.scan();

    #[cfg(feature = "board")]
    let _dns = Dns::start(home)?;

    let server = Server::start(home, networks)?;

    screen.set_setup(Some(AccessPoint {
        ssid: ssid.clone(),
        password,
    }));
    log::info!(
        "setup: network {ssid} (the password is on the screen), portal on http://{}.{}.{}.{}/",
        home[0],
        home[1],
        home[2],
        home[3]
    );

    let result = setup::run(&mut SetupDevice { net, server, idle }, store);

    screen.set_setup(None);
    log::info!("setup: finished");

    Ok(result?)
}
