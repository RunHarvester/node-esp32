//! RunHarvester Node firmware for LilyGo T-Display-S3 (NerdMiner v2 hardware).
//!
//! Network, NVS secrets, SNTP, the API client and the tunnel: a signed upgrade to the gateway,
//! up to 16 proxied connections, speed and monthly traffic limits, reconnects and the node state model. The
//! screen and the two buttons (`screen.rs`, `panel_*.rs`); the first start (`portal.rs`: setup network and
//! captive portal), pairing by the device flow and the factory reset (`provision.rs`). Dev builds can still hand the
//! account over with the serial command `provision <refresh_token>`.

#[cfg(all(feature = "board", feature = "qemu"))]
compile_error!(
    "features `board` and `qemu` are mutually exclusive; QEMU builds use `--no-default-features --features qemu`"
);
#[cfg(not(any(feature = "board", feature = "qemu")))]
compile_error!("enable exactly one of the features `board` or `qemu`");
#[cfg(all(feature = "c3", any(feature = "qemu", feature = "lte")))]
compile_error!("the feature `c3` is a board build without the display and the LTE modem of the T-Display-S3");

mod console;
mod device;
mod dial;
mod doh;
mod http;
#[cfg(all(feature = "board", feature = "lte"))]
mod lte;
mod memory;
mod net;
mod nvs;
mod ota;
#[cfg(not(feature = "c3"))]
#[cfg_attr(feature = "board", path = "panel_board.rs")]
#[cfg_attr(feature = "qemu", path = "panel_qemu.rs")]
mod panel;
mod portal;
mod probe;
mod provision;
#[cfg_attr(feature = "c3", path = "screen_headless.rs")]
mod screen;

use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use esp_idf_svc::{
    eventloop::EspSystemEventLoop,
    hal::peripherals::Peripherals,
    io::vfs::MountedEventfs,
    log::EspLogger,
    nvs::EspDefaultNvsPartition,
    sntp::{EspSntp, SyncStatus},
    sys,
};
use rh_fw_logic::{
    account::Account,
    api::{self, HttpApi},
    backoff::backoff_delay,
    config, default_name,
    gate::Limits,
    lte::Uplink,
    memory::MemoryGuard,
    model::Status,
    ota::Probation,
    serial::Command,
    store::{Store, API_URL, SETUP_DONE},
    supervisor::{Hooks, Shared, Supervisor},
    ticker::Ticker,
    traffic::Budget,
    tunnel::{WsDialer, MAX_STREAMS},
    udp::UdpAssociations,
    PLATFORM,
};
use rh_tunnel_protocol::SessionLimits;
use tokio::sync::{mpsc::UnboundedReceiver, Notify};

use crate::{dial::EspConnector, http::EspTransport, nvs::NvsStore, screen::Screen};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const TIME_LOG_INTERVAL: Duration = Duration::from_secs(5);
/// tokio's blocking pool runs DNS lookups; esp-idf takes thread stacks from internal RAM, so they stay small.
const BLOCKING_STACK_BYTES: usize = 12 * 1024;
/// The pool is filled at boot and its threads never exit: tokio panics when it cannot spawn one, and under load the
/// internal heap often has no 12 KB block left (3 reboots in 5 min of 32 downloads with a 2 s keep-alive).
const BLOCKING_THREADS: usize = 2;
const BLOCKING_KEEP_ALIVE: Duration = Duration::from_secs(365 * 24 * 3600);

type NodeAccount = Account<Arc<NvsStore>, HttpApi<EspTransport>>;
type SharedSntp = Arc<Mutex<Option<EspSntp<'static>>>>;

/// What a serial command can reach.
#[derive(Clone)]
struct Ctx {
    probation: Arc<Probation>,
    store: Arc<NvsStore>,
    account: Arc<NodeAccount>,
    shared: Shared,
    screen: Screen,
}

fn main() -> anyhow::Result<()> {
    esp_idf_svc::sys::link_patches();
    EspLogger::initialize_default();

    let target = if cfg!(feature = "qemu") { "qemu" } else { "board" };

    log::info!("RunHarvester Node {APP_VERSION} ({PLATFORM}, {target})");
    memory::log_boot("boot");

    // An image the bootloader started for the first time is on trial until its first tunnel.
    let probation = ota::probation(ota::running_unverified());

    // The logo is on the glass before anything slow starts.
    let screen = Screen::start();

    let peripherals = Peripherals::take()?;
    let sysloop = EspSystemEventLoop::take()?;
    let nvs_partition = EspDefaultNvsPartition::take()?;
    let store = Arc::new(NvsStore::open(nvs_partition.clone(), "rh")?);

    ota::spawn_rollback_watch(probation.clone(), store.clone());
    #[cfg(feature = "dev-insecure")]
    ota::crash_if_asked(&probation);
    let mut commands = console::spawn();
    let api_url = api_url(&store);
    let account = Arc::new(Account::new(store.clone(), HttpApi::new(EspTransport, &api_url)?));
    let limits = Limits::load(&*store);
    let floor = memory::floor();
    let mut shared = Shared::new(limits, MemoryGuard::new(memory::free, floor), Instant::now());

    shared.resolver = Arc::new(http::resolver());
    shared.udp = Arc::new(UdpAssociations::new(memory::udp_limits()));

    let ctx = Ctx {
        probation,
        store,
        account,
        shared,
        screen,
    };

    log::info!("api url: {api_url}");
    log::info!(
        "limits: month {} MB, speed {} Mbit/s (0 = no limit); connection floor: internal {} B, PSRAM {} B; {MAX_STREAMS} streams",
        limits.month_mb,
        limits.rate_kbit / 1000,
        floor.internal,
        floor.psram
    );
    memory::log_udp(&ctx.shared.udp.limits());

    let mut net = net::Net::new(peripherals, sysloop, nvs_partition, ctx.shared.link.clone())?;

    // A node that was never set up (or was reset) raises its setup network and portal first.
    if ctx.store.get(SETUP_DONE).ok().flatten().is_none() {
        let mut idle = || {
            while let Ok(command) = commands.try_recv() {
                apply(command, &ctx);
            }

            if ctx.screen.take_reset() {
                provision::factory_reset(&ctx.account, &ctx.screen);
            }
        };

        portal::run(&mut net, &ctx.store, &ctx.screen, mac(), &mut idle)?;

        // The owner chose the limits in the portal.
        let limits = Limits::load(&*ctx.store);

        ctx.shared.gate.set_limits(limits);
        log::info!(
            "limits: month {} MB, speed {} Mbit/s (0 = no limit)",
            limits.month_mb,
            limits.rate_kbit / 1000
        );
    }

    ctx.screen.step(if cfg!(feature = "qemu") {
        "Connecting to network"
    } else if Uplink::load(&*ctx.store) == Uplink::Lte {
        "Connecting to LTE"
    } else {
        "Connecting to Wi-Fi"
    });
    connect_network(&mut net, &ctx, &mut commands);
    log::info!("network up, ip {}", net.ip()?);
    let keeper = net.keeper(&*ctx.store);
    memory::log_boot("network up");
    ctx.screen.step("Setting the clock");

    // Nothing that checks certificates or signatures runs before the clock is right.
    let sntp: SharedSntp = Arc::new(Mutex::new(Some(wait_for_time(&mut net, &ctx, &mut commands)?)));

    // tokio's reactor needs eventfd; the VFS driver has to be mounted before the runtime exists.
    let _eventfs = MountedEventfs::mount(5)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_stack_size(BLOCKING_STACK_BYTES)
        .max_blocking_threads(BLOCKING_THREADS)
        .thread_keep_alive(BLOCKING_KEEP_ALIVE)
        .build()?;

    // Concurrent sleepers make the pool spawn every thread now, while the heap is still whole.
    runtime.block_on(async {
        let sleepers: Vec<_> = (0..BLOCKING_THREADS)
            .map(|_| tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(50))))
            .collect();
        for sleeper in sleepers {
            let _ = sleeper.await;
        }
    });

    // The state machines are big futures: keep them on the heap, not on the 32 KB main stack.
    runtime.block_on(Box::pin(run(ctx, commands, sntp, keeper)));

    Ok(())
}

/// The tunnel supervisor, the once-a-second bookkeeping, the serial commands and the helpers around them, all on the
/// one runtime thread.
async fn run(ctx: Ctx, mut commands: UnboundedReceiver<Command>, sntp: SharedSntp, keeper: net::Keeper) {
    let exit_wanted = Arc::new(Notify::new());
    let reset_reason = device::reset_reason();

    ctx.screen.attach(ctx.shared.clone());
    log::info!("reset reason: {reset_reason}");

    let ota_wanted = Arc::new(Notify::new());
    let hooks = EspHooks {
        sntp,
        exit_wanted: exit_wanted.clone(),
        ota_wanted: ota_wanted.clone(),
        probation: ctx.probation.clone(),
        store: ctx.store.clone(),
    };
    let dialer = WsDialer {
        connector: EspConnector,
        app_version: APP_VERSION,
        limits: SessionLimits::streams(MAX_STREAMS),
        udp: ctx.shared.udp.limits().offered(),
    };
    let supervisor = Supervisor::new(
        ctx.account.clone(),
        dialer,
        hooks,
        ctx.shared.clone(),
        default_name(mac()),
        APP_VERSION,
        jitter,
    );
    let now = Instant::now();
    let budget = Budget::load(ctx.store.clone(), unix_now(), now);

    log::info!(
        "traffic counters from flash: this month {} B, today {} B",
        budget.month_bytes(),
        budget.today_bytes()
    );

    let ticker = Ticker::new(ctx.shared.clone(), budget, unix_now(), now);

    tokio::join!(
        Box::pin(supervisor.run()),
        Box::pin(ticker.run(unix_now)),
        Box::pin(serve_commands(&ctx, &mut commands)),
        Box::pin(look_up_exit_address(ctx.shared.clone(), exit_wanted)),
        Box::pin(memory::log_forever(ctx.shared.clone())),
        Box::pin(log_status_changes(ctx.shared.clone())),
        Box::pin(refresh_device_info(ctx.screen.clone(), ctx.store.clone(), reset_reason)),
        Box::pin(provision::pair(&ctx.account, &ctx.shared, &ctx.screen)),
        Box::pin(provision::watch_reset(&ctx.account, &ctx.screen)),
        Box::pin(net::keep_link_up(keeper, jitter)),
        Box::pin(ota::run(
            ctx.shared.clone(),
            ctx.store.clone(),
            ota_wanted,
            APP_VERSION,
            jitter
        )),
    );
}

struct EspHooks {
    sntp: SharedSntp,
    exit_wanted: Arc<Notify>,
    ota_wanted: Arc<Notify>,
    probation: Arc<Probation>,
    store: Arc<NvsStore>,
}

impl Hooks for EspHooks {
    /// The check starts at once instead of at its next daily turn.
    fn check_ota(&self) {
        log::info!("update required: checking for a new firmware now");
        self.ota_wanted.notify_one();
    }

    /// A fresh SNTP client asks again at once.
    fn resync_time(&self) {
        let mut sntp = self.sntp.lock().expect("sntp lock");

        *sntp = None;

        match EspSntp::new_default() {
            Ok(fresh) => *sntp = Some(fresh),
            Err(error) => log::error!("could not restart SNTP: {error}"),
        }
    }

    fn tunnel_up(&self) {
        ota::confirm(&self.probation, &self.store);
        self.exit_wanted.notify_one();
    }
}

/// After every (re)connect, ask again which address the world sees; empty on failure, never blocking.
async fn look_up_exit_address(shared: Shared, wanted: Arc<Notify>) {
    loop {
        wanted.notified().await;
        shared.model.set_exit(None);

        match probe::exit_address().await {
            Ok(exit) => {
                log::info!(
                    "exit address known (country {})",
                    exit.country.as_deref().unwrap_or("?")
                );
                shared.model.set_exit(Some(exit));
            }
            Err(error) => log::warn!("exit address unknown: {error}"),
        }
    }
}

/// The screen thread keeps its stack in PSRAM and may not read flash: this task reads the node id and network name from
/// NVS (and the signal, free memory) every two seconds and hands them over.
async fn refresh_device_info(screen: Screen, store: Arc<NvsStore>, reset_reason: &'static str) {
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    let mut ticks = 0u32;

    loop {
        interval.tick().await;
        let info = device::info(&*store, APP_VERSION, reset_reason);

        // Every 30 s the serial log gets the chip temperature and the signal the screen header shows.
        if ticks % 15 == 0 {
            if let Some(celsius) = info.chip_temp {
                log::info!("chip temperature: {celsius} C");
            }
            if let Some(dbm) = info.rssi {
                log::info!("signal: {dbm} dBm");
            }
        }

        ticks = ticks.wrapping_add(1);
        screen.set_device(info);
    }
}

/// One log line per change of the node status (the screen shows it; here the serial log does).
async fn log_status_changes(shared: Shared) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let mut last = None;

    loop {
        interval.tick().await;

        let status = shared.model.status(Instant::now());
        // The countdown of `GatewayUnreachable` changes every second; only a new attempt is news.
        let key = match &status {
            Status::GatewayUnreachable { attempt, .. } => Status::GatewayUnreachable {
                attempt: *attempt,
                retry_in: Duration::ZERO,
            },
            other => other.clone(),
        };

        if last.as_ref() != Some(&key) {
            log::info!("status: {}", status.describe());
            last = Some(key);
        }
    }
}

async fn serve_commands(ctx: &Ctx, commands: &mut UnboundedReceiver<Command>) {
    while let Some(command) = commands.recv().await {
        match command {
            #[cfg(feature = "dev-insecure")]
            Command::TlsCheck(host) => probe::tls_check(&host).await,
            other => apply(other, ctx),
        }
    }
}

/// Token exchange check, the `Api` rebuild and friends are all one call away from here; secrets are never printed.
fn apply(command: Command, ctx: &Ctx) {
    match command {
        #[cfg(feature = "dev-insecure")]
        Command::Provision(token) => match ctx.account.provision(&token) {
            Ok(()) => {
                log::info!("provisioned: refresh token stored ({} chars)", token.len());
                ctx.shared.wake.notify_one();
            }
            Err(error) => log::error!("provision failed: {error}"),
        },
        #[cfg(not(feature = "dev-insecure"))]
        Command::Provision(_) => log::warn!("`provision` needs a build with the dev-insecure feature; pair with the code on the screen"),
        #[cfg(feature = "dev-insecure")]
        Command::Api(url) => match ctx.account.api().set_api_url(&url) {
            Ok(()) => match ctx.store.set(API_URL, &url) {
                Ok(()) => log::info!("api url: {url}"),
                Err(error) => log::error!("api url not saved: {error}"),
            },
            Err(error) => log::error!("api url refused: {error}"),
        },
        #[cfg(not(feature = "dev-insecure"))]
        Command::Api(_) => log::warn!("`api` needs a build with the dev-insecure feature"),
        Command::Limits { month_mb, mbit_s } => {
            let limits = Limits {
                month_mb,
                rate_kbit: mbit_s.saturating_mul(1000),
            };

            match limits.save(&*ctx.store) {
                Ok(()) => {
                    ctx.shared.gate.set_limits(limits);
                    ctx.shared.refresh_pause(unix_now());
                    log::info!("limits: month {month_mb} MB, speed {mbit_s} Mbit/s (0 = no limit)");
                }
                Err(error) => log::error!("limits not saved: {error}"),
            }
        }
        Command::Pause => {
            ctx.shared.set_manual_pause(true, unix_now());
            log::info!("paused by the owner");
        }
        Command::Resume => {
            ctx.shared.set_manual_pause(false, unix_now());
            log::info!("resumed");
        }
        #[cfg(feature = "qemu")]
        Command::Btn(press) => ctx.screen.press(press),
        #[cfg(not(feature = "qemu"))]
        Command::Btn(_) => log::warn!("`btn` stands in for the buttons of a QEMU build"),
        #[cfg(feature = "dev-insecure")]
        Command::Dim(secs) => {
            ctx.screen.set_dim_after((secs > 0).then(|| Duration::from_secs(secs)));
            log::info!("screen dims after {} s", if secs > 0 { secs } else { 300 });
        }
        #[cfg(not(feature = "dev-insecure"))]
        Command::Dim(_) => log::warn!("`dim` needs a build with the dev-insecure feature"),
        #[cfg(feature = "dev-insecure")]
        Command::UiStatus(name) => match ui_status(&name) {
            Ok(status) => {
                log::info!("screen shows the status `{name}` (dev)");
                ctx.screen.force_status(status);
            }
            Err(()) => log::warn!("`uistatus`: online, connecting, revoked, update, signedout, replaced or real"),
        },
        #[cfg(not(feature = "dev-insecure"))]
        Command::UiStatus(_) => log::warn!("`uistatus` needs a build with the dev-insecure feature"),
        #[cfg(feature = "dev-insecure")]
        Command::MemFloor { internal_kb, psram_kb } => {
            ctx.shared.memory.set_floor(rh_fw_logic::memory::Free {
                internal: internal_kb * 1024,
                psram: psram_kb * 1024,
            });
            log::info!("connection floor: internal {internal_kb} KB, PSRAM {psram_kb} KB");
        }
        #[cfg(not(feature = "dev-insecure"))]
        Command::MemFloor { .. } => log::warn!("`memfloor` needs a build with the dev-insecure feature"),
        Command::TlsCheck(_) => log::warn!("`tlscheck` works in a dev-insecure build once the node is running"),
        Command::Invalid(name) => log::warn!(
            "`{name}`: wrong arguments (provision <token>, api <url>, limits <month_mb> <mbit_s>, pause, resume, btn short|long|both, dim <seconds>, uistatus <name>, memfloor <internal_kb> <psram_kb>, tlscheck <host>)"
        ),
        Command::Unknown(len) => log::warn!(
            "unknown command ({len} chars; known: provision, api, limits, pause, resume, btn, dim, uistatus, memfloor, tlscheck)"
        ),
    }
}

/// `uistatus` names for the screen test; `real` goes back to the model's own status.
#[cfg(feature = "dev-insecure")]
fn ui_status(name: &str) -> Result<Option<Status>, ()> {
    Ok(match name {
        "online" => Some(Status::Online),
        "connecting" => Some(Status::Connecting),
        "revoked" => Some(Status::Revoked),
        "update" => Some(Status::UpdateRequired),
        "signedout" => Some(Status::SignedOut),
        "replaced" => Some(Status::Replaced),
        "real" => None,
        _ => return Err(()),
    })
}

/// NVS override (set by the dev `api` command), else the build-time URL, else the production one. A candidate that
/// the build refuses (plain text to a LAN address without `dev-insecure`) is skipped with a warning.
fn api_url(store: &NvsStore) -> String {
    let stored = store.get(API_URL).ok().flatten().map(|url| ("NVS", url));

    for (source, url) in stored.into_iter().chain([("build", config::API_URL.to_owned())]) {
        match api::check_api_url(&url) {
            Ok(()) => return url,
            Err(error) => log::warn!("ignoring the {source} api url: {error}"),
        }
    }

    config::DEFAULT_API_URL.to_owned()
}

/// Before the runtime exists: the command, if one arrives within `timeout`. The factory-reset gesture is honoured
/// here too: a node stuck without a network must still be wipeable.
fn wait_command(commands: &mut UnboundedReceiver<Command>, ctx: &Ctx, timeout: Duration) -> Option<Command> {
    let deadline = Instant::now() + timeout;

    loop {
        if let Ok(command) = commands.try_recv() {
            return Some(command);
        }

        if ctx.screen.take_reset() {
            provision::factory_reset(&ctx.account, &ctx.screen);
        }

        if Instant::now() >= deadline {
            return None;
        }

        thread::sleep(Duration::from_millis(50));
    }
}

/// Blocks until the network is up (the owner's Wi-Fi or LTE modem on the board, the emulated Ethernet in QEMU), retrying
/// with backoff.
fn connect_network(net: &mut net::Net, ctx: &Ctx, commands: &mut UnboundedReceiver<Command>) {
    let mut attempt = 0u32;

    loop {
        match net.connect(&*ctx.store) {
            Ok(()) => return,
            Err(error) => {
                attempt += 1;

                let delay = backoff_delay(attempt, jitter());

                log::warn!(
                    "network connect failed ({error}), retry {attempt} in {}s",
                    delay.as_secs()
                );

                if let Some(command) = wait_command(commands, ctx, delay) {
                    apply(command, ctx);
                }
            }
        }
    }
}

/// Blocks until the first SNTP synchronisation. The link keeper starts only with the runtime, so a network lost before
/// the first answer (a router that is still booting) is joined again here.
fn wait_for_time(
    net: &mut net::Net,
    ctx: &Ctx,
    commands: &mut UnboundedReceiver<Command>,
) -> anyhow::Result<EspSntp<'static>> {
    let sntp = EspSntp::new_default()?;
    let started = Instant::now();
    let mut logged = Instant::now();

    log::info!("waiting for time: SNTP");

    while sntp.get_sync_status() != SyncStatus::Completed {
        if let Some(command) = wait_command(commands, ctx, Duration::from_millis(250)) {
            apply(command, ctx);
        }

        if logged.elapsed() >= TIME_LOG_INTERVAL {
            logged = Instant::now();
            log::info!("waiting for time: no SNTP answer yet, {}s", started.elapsed().as_secs());

            if !net.is_up() {
                log::warn!("the network went away before the clock was set, reconnecting");
                connect_network(net, ctx, commands);
            }
        }
    }

    log::info!(
        "time synced: unix {} after {}s",
        unix_now(),
        started.elapsed().as_secs()
    );

    Ok(sntp)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

fn mac() -> [u8; 6] {
    let mut mac = [0u8; 6];

    // SAFETY: the buffer is the 6 bytes the function writes.
    unsafe { sys::esp_efuse_mac_get_default(mac.as_mut_ptr()) };

    mac
}

fn jitter() -> f64 {
    // SAFETY: plain hardware RNG read.
    f64::from(unsafe { sys::esp_random() }) / f64::from(u32::MAX)
}

/// Target of `--wrap=adc_calc_hw_calibration_code` (see build.rs): QEMU has no working SAR ADC.
#[cfg(feature = "qemu")]
#[no_mangle]
extern "C" fn __wrap_adc_calc_hw_calibration_code(_adc_unit: u32, _atten: u32) {}
