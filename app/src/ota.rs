//! The board's side of the signed OTA update: HTTP for the manifest and the image, the inactive OTA
//! partition, the daily and the 426-triggered check, and the rollback of an image that never brought a tunnel up.
//! What is decided (signature, version, size, SHA-256, the trial time) lives in `rh_fw_logic::ota` and is tested on the
//! host.

use std::{
    io,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use esp_idf_svc::{
    hal::reset,
    http::{
        client::{Configuration, EspHttpConnection},
        Method,
    },
    ota::EspOta,
    sys::{self, esp_crt_bundle_attach, EspError},
};
use rh_fw_logic::{
    model::Status,
    ota::{
        begin_attempt, check_and_install, end_attempt, load_failed, settle_attempt, wait_after, Fetch, Flash, Outcome,
        Probation, Request, Sink, UpdateError, Version, FIRST_CHECK_DELAY, ROLLBACK_AFTER,
    },
    store::{Store, NODE_ID},
    supervisor::Shared,
};
use tokio::sync::{oneshot, Notify};

use crate::nvs::NvsStore;

/// The public key that has to have signed the manifest: the release key of the product, or in a QEMU test build the
/// test key from `RH_OTA_TEST_KEY`.
#[cfg(feature = "ota-test-key")]
const RELEASE_KEY: &str = env!("RH_OTA_TEST_KEY");
#[cfg(not(feature = "ota-test-key"))]
const RELEASE_KEY: &str = rh_fw_logic::ota::RELEASE_PUBLIC_KEY;

#[cfg(all(feature = "ota-test-key", not(feature = "qemu")))]
compile_error!("the `ota-test-key` feature is for QEMU test builds only: a board trusts the release key alone");

/// The check runs on its own thread: the HTTP client and the TLS handshake block, and the tunnel must go on meanwhile.
/// Internal RAM, because the thread writes flash.
const JOB_STACK_BYTES: usize = 16 * 1024;
const PIECE_BYTES: usize = 4096;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Shortened by build variables in `dev-insecure` builds (QEMU scenarios); a product build always uses the defaults.
#[cfg(feature = "dev-insecure")]
fn tuned(variable: Option<&str>, default: Duration) -> Duration {
    variable
        .and_then(|secs| secs.parse().ok())
        .map_or(default, Duration::from_secs)
}

#[cfg(not(feature = "dev-insecure"))]
fn tuned(_: Option<&str>, default: Duration) -> Duration {
    default
}

/// A thread on the core of the calling (runtime) thread at its priority, like the screen thread: flash writes of the
/// update with both cores busy made the emulator panic now and then (see the README), one core does not.
fn spawn_pinned(name: &'static std::ffi::CStr, stack: usize, work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    // SAFETY: plain pthread configuration calls for the calling thread; the setting is taken back right after.
    unsafe {
        let mut config = sys::esp_pthread_get_default_config();

        config.pin_to_core = esp_idf_svc::hal::cpu::core() as i32;
        config.thread_name = name.as_ptr();
        config.prio = 1;
        sys::esp_pthread_set_cfg(&config);
    }

    let spawned = thread::Builder::new().stack_size(stack).spawn(work);

    // SAFETY: back to the default configuration for every other thread.
    unsafe {
        sys::esp_pthread_set_cfg(&sys::esp_pthread_get_default_config());
    }

    spawned.map(drop)
}

fn transport(error: impl std::fmt::Display) -> UpdateError {
    UpdateError::Io(io::Error::other(error.to_string()))
}

struct EspFetch;

impl EspFetch {
    fn open(url: &str) -> Result<EspHttpConnection, UpdateError> {
        let mut connection = EspHttpConnection::new(&Configuration {
            buffer_size: Some(4096),
            buffer_size_tx: Some(1024),
            timeout: Some(HTTP_TIMEOUT),
            crt_bundle_attach: Some(esp_crt_bundle_attach),
            ..Default::default()
        })
        .map_err(transport)?;

        connection.initiate_request(Method::Get, url, &[]).map_err(transport)?;
        connection.initiate_response().map_err(transport)?;

        match connection.status() {
            200 => Ok(connection),
            other => Err(UpdateError::Status(other)),
        }
    }
}

impl Fetch for EspFetch {
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, UpdateError> {
        let mut connection = Self::open(url)?;
        let mut body = Vec::new();
        let mut piece = [0u8; 1024];

        loop {
            let read = connection.read(&mut piece).map_err(transport)?;

            if read == 0 {
                return Ok(body);
            }

            if body.len() + read > limit {
                return Err(UpdateError::TooLarge { limit: limit as u64 });
            }

            body.extend_from_slice(&piece[..read]);
        }
    }

    fn stream(&self, url: &str, sink: &mut Sink<'_>) -> Result<(), UpdateError> {
        let mut connection = Self::open(url)?;
        let mut piece = vec![0u8; PIECE_BYTES];

        loop {
            let read = connection
                .read(&mut piece)
                .map_err(|error| transport(format!("download interrupted: {error}")))?;

            if read == 0 {
                return Ok(());
            }

            sink(&piece[..read])?;
        }
    }
}

struct EspFlash;

impl Flash for EspFlash {
    fn install(
        &mut self,
        size: u64,
        fill: &mut dyn FnMut(&mut Sink<'_>) -> Result<(), UpdateError>,
    ) -> Result<(), UpdateError> {
        let mut ota = EspOta::new().map_err(transport)?;
        let size = usize::try_from(size).map_err(transport)?;
        let mut update = ota.initiate_update_with_known_size(size).map_err(transport)?;

        // A failure drops `update`, which abandons the slot: the boot partition is only set by `complete`, after the
        // size and the hash were checked.
        fill(&mut |piece| update.write(piece).map_err(transport))?;
        update.complete().map_err(transport)
    }
}

/// Whether the bootloader started this image for the first time and waits for it to confirm itself.
pub fn running_unverified() -> bool {
    let mut state = sys::esp_ota_img_states_t_ESP_OTA_IMG_UNDEFINED;

    // SAFETY: the running partition is a static entry of the partition table; the state is written into `state`.
    // An image that was not started through OTA (the first flash) has no state and gives an error: not unverified.
    let known =
        unsafe { sys::esp_ota_get_state_partition(sys::esp_ota_get_running_partition(), &mut state) } == sys::ESP_OK;

    known
        && matches!(
            state,
            sys::esp_ota_img_states_t_ESP_OTA_IMG_NEW | sys::esp_ota_img_states_t_ESP_OTA_IMG_PENDING_VERIFY
        )
}

/// The trial of a new image: the first tunnel confirms it, [`ROLLBACK_AFTER`] without one rolls the board back.
pub fn probation(unverified: bool) -> Arc<Probation> {
    let timeout = tuned(option_env!("RH_OTA_ROLLBACK_SECS"), ROLLBACK_AFTER);

    if unverified {
        log::warn!(
            "ota: new firmware on trial; it needs a tunnel within {} s, or the board goes back",
            timeout.as_secs()
        );
    }

    Arc::new(Probation::new(unverified, Instant::now(), timeout))
}

/// The first successful tunnel: the image stays (the bootloader will not roll it back any more) and the attempt is over.
pub fn confirm(probation: &Probation, store: &NvsStore) {
    if probation.confirm() {
        // SAFETY: plain call; with rollback enabled it sets the running image's state to valid.
        match EspError::convert(unsafe { sys::esp_ota_mark_app_valid_cancel_rollback() }) {
            Ok(()) => log::info!("ota: new firmware confirmed by its first tunnel"),
            Err(error) => log::error!("ota: could not mark the new firmware valid: {error}"),
        }

        if let Err(error) = end_attempt(store) {
            log::warn!("ota: could not clear the attempt record: {error}");
        }
    }
}

/// Test builds only: the new image crashes at once, the way a broken release would; the bootloader goes back by itself.
#[cfg(feature = "dev-insecure")]
pub fn crash_if_asked(probation: &Probation) {
    if option_env!("RH_OTA_TEST_CRASH").is_some() && probation.is_pending() {
        log::error!("ota: test build: crashing before the trial ends");
        std::process::abort();
    }
}

/// Runs from the start of the program, before the network: an image whose Wi-Fi or tunnel never comes up still goes back.
pub fn spawn_rollback_watch(probation: Arc<Probation>, store: Arc<NvsStore>) {
    if !probation.is_pending() {
        return;
    }

    spawn_pinned(c"rollback", 8192, move || {
        while probation.is_pending() {
            thread::sleep(Duration::from_secs(1));

            if probation.expired(Instant::now()) {
                log::error!("ota: no tunnel on the new firmware in time; rolling back to the previous one");

                // The previous firmware finds the attempt record at its start and notes this version as failed.
                // SAFETY: marks the running image invalid and restarts into the other slot; returns only when
                // there is no other image to go back to.
                let error = EspError::convert(unsafe { sys::esp_ota_mark_app_invalid_rollback_and_reboot() });

                // Nothing to go back to: staying up beats a boot loop, and the image is made valid for good.
                log::error!("ota: rollback is not possible ({error:?}); keeping this firmware");
                confirm(&probation, &store);
                return;
            }
        }
    })
    .expect("spawn rollback thread");
}

/// The daily check and the one `Hooks::check_ota` asks for after a 426, for ever on the runtime.
pub async fn run(
    shared: Shared,
    store: Arc<NvsStore>,
    wanted: Arc<Notify>,
    version: &'static str,
    jitter: fn() -> f64,
) {
    // The first check comes 2 minutes after the start plus up to 2 more, so a fleet that restarted together spreads out.
    let mut wait = tuned(option_env!("RH_OTA_FIRST_CHECK_SECS"), FIRST_CHECK_DELAY).mul_f64(1.0 + jitter());

    // The clock is right here (SNTP came first). An image that went back before this start is noted as failed.
    if let Ok(running) = Version::parse(version) {
        if let Some(failed) = settle_attempt(&*store, &running, unix_now()) {
            log::warn!(
                "ota: {} went back (a reset or no tunnel before it was confirmed); it is not tried again",
                failed.version
            );
        }
    }

    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = wanted.notified() => {}
        }

        let status = shared.model.status(Instant::now());
        // While the gateway refuses this version, the check is allowed to take a release the rollout skips.
        let required = matches!(status, Status::UpdateRequired);
        // Without an account there is no tunnel to confirm a new image: it would only be rolled back.
        let linked = !matches!(status, Status::SignedOut | Status::Revoked);

        log::info!(
            "ota: checking for a new firmware{}",
            if required {
                " (the gateway requires an update)"
            } else {
                ""
            }
        );

        match check(store.clone(), version, required, linked).await {
            Ok(Outcome::Installed(new)) => {
                // The next start (this one or the one after a rollback) reads this to tell a failed attempt.
                if let Err(error) = begin_attempt(&*store, &new) {
                    log::warn!("ota: could not record the attempt: {error}");
                }

                log::info!("ota: firmware {new} installed, restarting");
                // Let the log leave the serial port.
                tokio::time::sleep(Duration::from_millis(500)).await;
                reset::restart();
            }
            Ok(Outcome::NotLinked) => {
                log::info!("ota: not linked to an account: no update (it could not come online, so it would go back)");
                wait = wait_after(false, jitter());
            }
            Ok(Outcome::Skipped(skipped)) => {
                log::warn!("ota: {skipped} failed on this board before and is not tried again");
                wait = wait_after(!required, jitter());
            }
            Ok(Outcome::UpToDate) => {
                log::info!("ota: the firmware is up to date");
                wait = wait_after(!required, jitter());
            }
            Err(error) => {
                log::warn!("ota: the update was not installed: {error}");
                wait = wait_after(false, jitter());
            }
        }

        log::info!("ota: next check in {} min", wait.as_secs() / 60);
    }
}

async fn check(
    store: Arc<NvsStore>,
    version: &'static str,
    required: bool,
    linked: bool,
) -> Result<Outcome, UpdateError> {
    let (done, result) = oneshot::channel();

    spawn_pinned(c"ota", JOB_STACK_BYTES, move || {
        let _ = done.send(job(&store, version, required, linked));
    })
    .map_err(transport)?;

    result.await.map_err(transport)?
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

fn job(store: &NvsStore, version: &str, required: bool, linked: bool) -> Result<Outcome, UpdateError> {
    let current = Version::parse(version).map_err(transport)?;
    let node_id = store.get(NODE_ID).ok().flatten();
    let failed = load_failed(store);

    check_and_install(
        &Request {
            manifest_url: rh_fw_logic::config::MANIFEST_URL,
            release_key: RELEASE_KEY,
            current: &current,
            node_id: node_id.as_deref(),
            now_unix: unix_now(),
            gateway_requires_update: required,
            failed: failed.as_ref(),
            tunnel_possible: linked,
        },
        &EspFetch,
        &mut EspFlash,
    )
}
