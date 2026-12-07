//! Signed OTA without esp-idf: the same signed `manifest.json` + `manifest.json.sig` the desktop
//! updater reads (`rh-node-update`), checked with the release key, then the image of this board goes into the inactive
//! OTA slot with its size and SHA-256 verified. The slot only becomes the next boot after every check passed, so a bad
//! signature, a cut connection or a wrong hash leaves the running firmware alone.
//!
//! The device side (`Fetch`: HTTP, `Flash`: the OTA partition) is behind traits; the new firmware stays on probation
//! ([`Probation`]) until its first tunnel is up. A version that went back (the bootloader rolled it back after a reset, or
//! the trial ran out) is remembered ([`settle_attempt`]) and not installed again, except for a mandatory update after a pause.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use rh_node_update::{
    decide,
    manifest::{parse_public_key, verify_manifest},
    Platform, UpdateDecision, UpdateInputs, SIGNATURE_SUFFIX,
};
use rh_tunnel_protocol::net_policy::{is_secure_url, Transport};
use sha2::{Digest, Sha256};

use crate::{
    store::{Store, OTA_BAD_VERSION, OTA_TRY_VERSION},
    Result as StoreResult,
};

pub use rh_node_update::{UpdateError, Version, RELEASE_PUBLIC_KEY};

/// A new image that has not brought a tunnel up after this long is rolled back.
pub const ROLLBACK_AFTER: Duration = Duration::from_secs(10 * 60);
/// First check after the start: the tunnel gets a head start.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(2 * 60);
/// Once a day.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// After a failed check, or while the gateway keeps asking for an update that is not there.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// Spread so a fleet that started together does not hit the website in the same second.
pub const CHECK_JITTER: Duration = Duration::from_secs(60 * 60);

/// A mandatory update (the gateway answers 426) may try a version again that went back, once this long has passed:
/// the failure may have been a gateway, Wi-Fi or API outage, and a node below the minimum version has no tunnel to lose.
pub const RETRY_REQUIRED_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

/// A manifest or signature bigger than this is not ours (the desktop allows 1 MiB; a manifest is a few KB). The body
/// is read into the heap, where big blocks go to PSRAM.
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_SIGNATURE_BYTES: usize = 1024;

/// Where the next piece of the image goes.
pub type Sink<'a> = dyn FnMut(&[u8]) -> Result<(), UpdateError> + 'a;

pub trait Fetch {
    /// `GET url` into memory; a body over `limit` bytes is an error.
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, UpdateError>;
    /// `GET url`, the body goes to `sink` piece by piece; an error of the sink stops the transfer.
    fn stream(&self, url: &str, sink: &mut Sink<'_>) -> Result<(), UpdateError>;
}

pub trait Flash {
    /// Opens the inactive OTA slot for an image of `size` bytes and runs `fill` with a writer for it. Only when `fill`
    /// returns `Ok` (and the device accepts the image) the slot becomes the next boot; otherwise it is abandoned.
    fn install(
        &mut self,
        size: u64,
        fill: &mut dyn FnMut(&mut Sink<'_>) -> Result<(), UpdateError>,
    ) -> Result<(), UpdateError>;
}

pub struct Request<'a> {
    pub manifest_url: &'a str,
    /// Base64 of the 32-byte ed25519 release key (`RELEASE_PUBLIC_KEY`; a test build brings its own).
    pub release_key: &'a str,
    pub current: &'a Version,
    pub node_id: Option<&'a str>,
    pub now_unix: u64,
    /// The gateway answered 426: install even when this node is not in the rollout yet.
    pub gateway_requires_update: bool,
    /// An image of this board that went back before ([`load_failed`]); not tried again, see [`RETRY_REQUIRED_AFTER`].
    pub failed: Option<&'a FailedImage>,
    /// The node is linked to an account, so a new image can bring a tunnel up. An unlinked node (never paired, signed
    /// out, revoked) would only be rolled back after 10 minutes, so it installs nothing.
    pub tunnel_possible: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// `tunnel_possible` was false: nothing was even fetched.
    NotLinked,
    /// Nothing newer for this board (or not for this node's rollout yet).
    UpToDate,
    /// The newest version is the one that was rolled back before.
    Skipped(Version),
    /// The slot is written and set as the next boot: the board restarts now.
    Installed(Version),
}

/// One check: manifest, signature, decision, and when there is something newer the verified download into the slot.
pub fn check_and_install(
    request: &Request<'_>,
    fetch: &dyn Fetch,
    flash: &mut dyn Flash,
) -> Result<Outcome, UpdateError> {
    if !request.tunnel_possible {
        return Ok(Outcome::NotLinked);
    }

    ensure_secure(request.manifest_url)?;

    let key = parse_public_key(request.release_key)?;
    let manifest_bytes = fetch.get(request.manifest_url, MAX_MANIFEST_BYTES)?;
    let signature = fetch.get(
        &format!("{}{SIGNATURE_SUFFIX}", request.manifest_url),
        MAX_SIGNATURE_BYTES,
    )?;
    // Nothing of the manifest is read before the signature over its exact bytes is right.
    let manifest = verify_manifest(&manifest_bytes, &String::from_utf8_lossy(&signature), &key)?;
    let now = i64::try_from(request.now_unix)
        .ok()
        .and_then(|secs| DateTime::<Utc>::from_timestamp(secs, 0))
        .ok_or_else(|| UpdateError::Manifest("the clock is out of range".into()))?;

    manifest.ensure_current(now)?;

    let decision = decide(
        &manifest,
        UpdateInputs {
            current: request.current,
            platform: Platform::Esp32S3TDisplay,
            node_id: request.node_id,
            auto_install: true,
            gateway_requires_update: request.gateway_requires_update,
        },
    );
    let (UpdateDecision::DownloadAndInstallWhenIdle(target) | UpdateDecision::InstallNow(target)) = decision else {
        return Ok(Outcome::UpToDate);
    };

    if let Some(failed) = request.failed.filter(|failed| failed.version == target.version) {
        let paused = failed.at_unix.saturating_add(RETRY_REQUIRED_AFTER.as_secs());

        if !(request.gateway_requires_update && request.now_unix >= paused) {
            return Ok(Outcome::Skipped(target.version));
        }
    }

    ensure_secure(&target.artifact.url)?;

    let expected = target.artifact.size;

    if expected == 0 {
        return Err(UpdateError::Manifest("the firmware image is announced as empty".into()));
    }

    let wanted_hash = target.artifact.sha256.trim().to_ascii_lowercase();

    flash.install(expected, &mut |slot| {
        let mut hasher = Sha256::new();
        let mut written = 0u64;

        fetch.stream(&target.artifact.url, &mut |piece| {
            written += piece.len() as u64;

            if written > expected {
                return Err(UpdateError::TooLarge { limit: expected });
            }

            hasher.update(piece);
            slot(piece)
        })?;

        // A connection cut short ends the stream early without an error of its own: the size says so.
        if written != expected {
            return Err(UpdateError::WrongSize {
                expected,
                actual: written,
            });
        }

        let hash: String = hasher
            .finalize_reset()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();

        if hash != wanted_hash {
            return Err(UpdateError::HashMismatch);
        }

        Ok(())
    })?;

    Ok(Outcome::Installed(target.version))
}

/// The same URL rule as every other credential-less request of the node: TLS, or with `dev-insecure` a LAN.
fn ensure_secure(url: &str) -> Result<(), UpdateError> {
    if is_secure_url(url, Transport::Http) {
        Ok(())
    } else {
        Err(UpdateError::InsecureUrl(url.to_owned()))
    }
}

/// An image that did not make it: its version and when the failure was noticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedImage {
    pub version: Version,
    pub at_unix: u64,
}

pub fn load_failed(store: &dyn Store) -> Option<FailedImage> {
    let text = store.get(OTA_BAD_VERSION).ok().flatten()?;
    let (version, at) = text.split_once(' ')?;

    Some(FailedImage {
        version: Version::parse(version).ok()?,
        at_unix: at.parse().ok()?,
    })
}

/// Written right after the new image is in its slot, before the restart: "this version is on trial".
pub fn begin_attempt(store: &dyn Store, version: &Version) -> StoreResult<()> {
    store.set(OTA_TRY_VERSION, &version.to_string())
}

/// The new image's first tunnel: the attempt succeeded.
pub fn end_attempt(store: &dyn Store) -> StoreResult<()> {
    store.delete(OTA_TRY_VERSION)
}

/// At the start of the running image: when an attempt is on record for another version than this one, that version
/// went back (a panic or reset before the trial ended, or the trial ran out) and is noted as failed. Returns it.
pub fn settle_attempt(store: &dyn Store, running: &Version, now_unix: u64) -> Option<FailedImage> {
    let tried = Version::parse(&store.get(OTA_TRY_VERSION).ok().flatten()?).ok();

    // The running image is the one on trial: the record stays until its first tunnel ends it (`end_attempt`), so a
    // rollback after this start is still noticed. Anything else (another version, garbage) is settled now.
    if tried.as_ref() == Some(running) {
        return None;
    }

    let Some(version) = tried else {
        // Garbage: nothing to note.
        let _ = store.delete(OTA_TRY_VERSION);
        return None;
    };
    let failed = FailedImage {
        version,
        at_unix: now_unix,
    };

    // The failure is written first: if that fails the attempt record stays and the next start tries again.
    store
        .set(OTA_BAD_VERSION, &format!("{} {}", failed.version, failed.at_unix))
        .ok()?;
    let _ = store.delete(OTA_TRY_VERSION);

    Some(failed)
}

/// How long to wait before the next check: a regular one after a settled answer, a sooner one after trouble.
pub fn wait_after(settled: bool, jitter: f64) -> Duration {
    (if settled { CHECK_INTERVAL } else { RETRY_INTERVAL }) + CHECK_JITTER.mul_f64(jitter.clamp(0.0, 1.0))
}

/// The trial time of a freshly installed image: confirmed by its first tunnel, expired after `timeout`.
pub struct Probation {
    pending: AtomicBool,
    deadline: Instant,
}

impl Probation {
    /// `unverified`: the bootloader says this image is booting for the first time. A normal boot has no trial.
    pub fn new(unverified: bool, now: Instant, timeout: Duration) -> Self {
        Self {
            pending: AtomicBool::new(unverified),
            deadline: now + timeout,
        }
    }

    /// The tunnel is up. `true` once, for the call that ends the trial: the caller marks the image valid.
    pub fn confirm(&self) -> bool {
        self.pending.swap(false, Ordering::SeqCst)
    }

    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// The trial is still open and its time is over: roll back.
    pub fn expired(&self, now: Instant) -> bool {
        self.is_pending() && now >= self.deadline
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::store::MemoryStore;

    const URL: &str = "https://runharvester.com/node/releases/manifest.json";
    const IMAGE: &[u8] = b"\xe9fake esp32s3 app image, long enough to cut in half";

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    fn key_text() -> String {
        BASE64.encode(signing_key().verifying_key().to_bytes())
    }

    fn sha256(bytes: &[u8]) -> String {
        Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// A signed manifest of version 0.2.0 whose board artifact is `IMAGE` (or absent for another board).
    fn manifest(with_board: bool) -> Vec<u8> {
        let mut artifacts =
            serde_json::json!({ "windows-x86_64": { "url": "https://x/win", "sha256": "00", "size": 1 } });

        if with_board {
            artifacts["esp32s3-tdisplay"] = serde_json::json!({
                "url": "https://runharvester.com/node/releases/0.2.0/rh-esp32s3.bin",
                "sha256": sha256(IMAGE),
                "size": IMAGE.len(),
            });
        }

        serde_json::json!({
            "schema": 1, "available": true, "latest": "0.2.0", "min_supported": "0.1.0", "rollout_percent": 100,
            "releases": [{ "version": "0.2.0", "published_at": "2026-12-01T00:00:00Z", "artifacts": artifacts }],
        })
        .to_string()
        .into_bytes()
    }

    fn sign_with(key: &SigningKey, bytes: &[u8]) -> Vec<u8> {
        BASE64.encode(key.sign(bytes).to_bytes()).into_bytes()
    }

    /// The website: the manifest, its signature and the image; `image` can be cut or altered.
    struct Site {
        manifest: Vec<u8>,
        signature: Vec<u8>,
        image: Vec<u8>,
        image_requests: Cell<u32>,
        /// The connection dies after this many bytes of the image.
        cut_at: Option<usize>,
    }

    fn site(manifest: Vec<u8>, signature: Vec<u8>) -> Site {
        Site {
            manifest,
            signature,
            image: IMAGE.to_vec(),
            image_requests: Cell::new(0),
            cut_at: None,
        }
    }

    impl Fetch for Site {
        fn get(&self, url: &str, _: usize) -> Result<Vec<u8>, UpdateError> {
            match url {
                URL => Ok(self.manifest.clone()),
                _ if url == format!("{URL}.sig") => Ok(self.signature.clone()),
                _ => Err(UpdateError::Status(404)),
            }
        }

        fn stream(&self, url: &str, sink: &mut Sink<'_>) -> Result<(), UpdateError> {
            assert!(url.ends_with("rh-esp32s3.bin"), "{url}");
            self.image_requests.set(self.image_requests.get() + 1);

            let end = self.cut_at.unwrap_or(self.image.len()).min(self.image.len());

            for piece in self.image[..end].chunks(8) {
                sink(piece)?;
            }

            Ok(())
        }
    }

    /// An OTA slot: `booted` is true only when the writer was filled without error.
    #[derive(Default)]
    struct Slot {
        written: RefCell<Vec<u8>>,
        booted: bool,
        opened: bool,
    }

    impl Flash for Slot {
        fn install(
            &mut self,
            size: u64,
            fill: &mut dyn FnMut(&mut Sink<'_>) -> Result<(), UpdateError>,
        ) -> Result<(), UpdateError> {
            self.opened = true;
            assert_eq!(size, IMAGE.len() as u64);
            fill(&mut |piece| {
                self.written.borrow_mut().extend_from_slice(piece);
                Ok(())
            })?;
            self.booted = true;
            Ok(())
        }
    }

    const NOW: u64 = 1_795_000_000;

    fn run(site: &Site, slot: &mut Slot, failed: Option<&FailedImage>) -> Result<Outcome, UpdateError> {
        run_at(site, slot, failed, NOW, false)
    }

    fn run_at(
        site: &Site,
        slot: &mut Slot,
        failed: Option<&FailedImage>,
        now_unix: u64,
        gateway_requires_update: bool,
    ) -> Result<Outcome, UpdateError> {
        check_and_install(
            &Request {
                manifest_url: URL,
                release_key: &key_text(),
                current: &Version::new(0, 1, 0),
                node_id: Some("node-1"),
                now_unix,
                gateway_requires_update,
                failed,
                tunnel_possible: true,
            },
            site,
            slot,
        )
    }

    fn signed(with_board: bool) -> Site {
        let bytes = manifest(with_board);
        let signature = sign_with(&signing_key(), &bytes);

        site(bytes, signature)
    }

    #[test]
    fn a_newer_signed_release_is_written_to_the_slot_and_becomes_the_next_boot() {
        let site = signed(true);
        let mut slot = Slot::default();

        assert_eq!(
            run(&site, &mut slot, None).unwrap(),
            Outcome::Installed(Version::new(0, 2, 0))
        );
        assert!(slot.booted);
        assert_eq!(*slot.written.borrow(), IMAGE);
    }

    #[test]
    fn a_bad_signature_is_refused_before_anything_is_downloaded() {
        // A manifest signed by another key, one altered after signing, and garbage instead of a signature.
        let stranger = SigningKey::from_bytes(&[9; 32]);
        let good = manifest(true);
        let mut altered = good.clone();

        altered.push(b' ');

        for (manifest, signature) in [
            (good.clone(), sign_with(&stranger, &good)),
            (altered, sign_with(&signing_key(), &good)),
            (good.clone(), b"not a signature".to_vec()),
        ] {
            let site = site(manifest, signature);
            let mut slot = Slot::default();

            assert!(matches!(run(&site, &mut slot, None), Err(UpdateError::BadSignature)));
            assert!(!slot.opened);
            assert_eq!(site.image_requests.get(), 0);
        }
    }

    #[test]
    fn the_release_key_of_the_product_does_not_accept_a_test_signature() {
        // A product build only trusts RELEASE_PUBLIC_KEY; the test key of these tests is not it.
        let site = signed(true);
        let mut slot = Slot::default();
        let outcome = check_and_install(
            &Request {
                manifest_url: URL,
                release_key: RELEASE_PUBLIC_KEY,
                current: &Version::new(0, 1, 0),
                node_id: None,
                now_unix: 1_795_000_000,
                gateway_requires_update: false,
                failed: None,
                tunnel_possible: true,
            },
            &site,
            &mut slot,
        );

        assert!(matches!(outcome, Err(UpdateError::BadSignature)));
        assert!(!slot.opened);
    }

    #[test]
    fn a_release_without_an_artifact_for_this_board_changes_nothing() {
        let site = signed(false);
        let mut slot = Slot::default();

        assert_eq!(run(&site, &mut slot, None).unwrap(), Outcome::UpToDate);
        assert!(!slot.opened);
        assert_eq!(site.image_requests.get(), 0);
    }

    #[test]
    fn a_cut_oversized_or_altered_image_never_becomes_the_next_boot() {
        // The connection dies halfway; more bytes than announced; right size, wrong bytes.
        let mut cut = signed(true);
        let mut longer = signed(true);
        let mut altered = signed(true);

        cut.cut_at = Some(IMAGE.len() / 2);
        longer.image.extend_from_slice(b"extra");
        altered.image[10] ^= 1;

        for site in [cut, longer, altered] {
            let mut slot = Slot::default();

            assert!(matches!(
                run(&site, &mut slot, None),
                Err(UpdateError::WrongSize { .. } | UpdateError::TooLarge { .. } | UpdateError::HashMismatch)
            ));
            assert!(slot.opened && !slot.booted);
        }
    }

    fn failed_at(at_unix: u64) -> FailedImage {
        FailedImage {
            version: Version::new(0, 2, 0),
            at_unix,
        }
    }

    #[test]
    fn a_version_that_went_back_is_not_installed_again_unless_it_is_mandatory_and_the_pause_is_over() {
        // (b): an ordinary update never retries; a mandatory one (426) does, but only 6 hours after the failure.
        let site = signed(true);
        let failed = failed_at(NOW);
        let mut slot = Slot::default();
        let skipped = Outcome::Skipped(Version::new(0, 2, 0));

        assert_eq!(run(&site, &mut slot, Some(&failed)).unwrap(), skipped);
        assert_eq!(
            run_at(&site, &mut slot, Some(&failed), NOW + 365 * 24 * 3600, false).unwrap(),
            skipped
        );
        assert_eq!(run_at(&site, &mut slot, Some(&failed), NOW, true).unwrap(), skipped);
        assert_eq!(
            run_at(&site, &mut slot, Some(&failed), NOW + 6 * 3600 - 1, true).unwrap(),
            skipped
        );
        assert!(!slot.opened);

        let installed = run_at(&site, &mut slot, Some(&failed), NOW + 6 * 3600, true).unwrap();

        assert_eq!(installed, Outcome::Installed(Version::new(0, 2, 0)));
        assert!(slot.booted);

        // Another version than the failed one is not held back.
        let mut other = Slot::default();
        let older = FailedImage {
            version: Version::new(0, 1, 5),
            at_unix: NOW,
        };

        assert!(matches!(
            run(&site, &mut other, Some(&older)),
            Ok(Outcome::Installed(_))
        ));
    }

    #[test]
    fn an_unlinked_node_installs_nothing_and_does_not_even_ask() {
        // (a): never paired, signed out or revoked: no tunnel, so the trial could only end in a rollback.
        let site = signed(true);
        let mut slot = Slot::default();
        let outcome = check_and_install(
            &Request {
                manifest_url: URL,
                release_key: &key_text(),
                current: &Version::new(0, 1, 0),
                node_id: None,
                now_unix: NOW,
                gateway_requires_update: true,
                failed: None,
                tunnel_possible: false,
            },
            &site,
            &mut slot,
        );

        assert_eq!(outcome.unwrap(), Outcome::NotLinked);
        assert!(!slot.opened);
        assert_eq!(site.image_requests.get(), 0);
    }

    #[test]
    fn a_rollback_the_bootloader_did_by_itself_is_noticed_at_the_next_start() {
        // P2-1: the new image panicked before the trial ended; the old one starts and finds the record.
        let store = MemoryStore::default();
        let new = Version::new(0, 2, 0);
        let old = Version::new(0, 1, 0);

        begin_attempt(&store, &new).unwrap();

        // The new image itself starts: its attempt is on trial, nothing is wrong, and the record stays for a later rollback.
        assert_eq!(settle_attempt(&store, &new, NOW), None);
        assert!(store.get(OTA_BAD_VERSION).unwrap().is_none());
        assert!(store.get(OTA_TRY_VERSION).unwrap().is_some());

        // It confirmed itself (end_attempt): a later start of the same image finds nothing.
        begin_attempt(&store, &new).unwrap();
        end_attempt(&store).unwrap();
        assert_eq!(settle_attempt(&store, &new, NOW), None);

        // It never confirmed and the old image runs again: the version is noted as failed, the record is gone.
        begin_attempt(&store, &new).unwrap();

        let failed = settle_attempt(&store, &old, NOW).unwrap();

        assert_eq!(
            failed,
            FailedImage {
                version: new.clone(),
                at_unix: NOW
            }
        );
        assert_eq!(load_failed(&store), Some(failed));
        assert!(store.get(OTA_TRY_VERSION).unwrap().is_none());
        assert_eq!(settle_attempt(&store, &old, NOW + 1), None);

        // A store that refuses the write must not lose the attempt: the next start settles it.
        begin_attempt(&store, &new).unwrap();
        *store.fail_writes.lock().unwrap() = true;
        assert_eq!(settle_attempt(&store, &old, NOW), None);
        *store.fail_writes.lock().unwrap() = false;
        assert_eq!(store.get(OTA_TRY_VERSION).unwrap().as_deref(), Some("0.2.0"));
        assert!(settle_attempt(&store, &old, NOW + 2).is_some());
    }

    #[test]
    fn plain_text_urls_stay_off_the_public_internet() {
        // Neither the manifest nor the image URL it names may be plain http to a public host.
        let site = signed(true);
        let mut slot = Slot::default();
        let outcome = check_and_install(
            &Request {
                manifest_url: "http://runharvester.com/node/releases/manifest.json",
                release_key: &key_text(),
                current: &Version::new(0, 1, 0),
                node_id: None,
                now_unix: 1_795_000_000,
                gateway_requires_update: false,
                failed: None,
                tunnel_possible: true,
            },
            &site,
            &mut slot,
        );

        assert!(matches!(outcome, Err(UpdateError::InsecureUrl(_))));
    }

    #[test]
    fn the_trial_ends_with_the_first_tunnel_or_with_the_clock() {
        let start = Instant::now();
        let minute = Duration::from_secs(60);

        // A fresh image: confirmed once by the tunnel, and then never expires.
        let fresh = Probation::new(true, start, ROLLBACK_AFTER);

        assert!(fresh.is_pending() && !fresh.expired(start + ROLLBACK_AFTER - minute));
        assert!(fresh.confirm());
        assert!(!fresh.confirm());
        assert!(!fresh.expired(start + ROLLBACK_AFTER * 2));

        // No tunnel in time: roll back.
        let stuck = Probation::new(true, start, ROLLBACK_AFTER);

        assert!(stuck.expired(start + ROLLBACK_AFTER));

        // An ordinary boot has no trial: nothing to confirm, nothing to roll back.
        let normal = Probation::new(false, start, ROLLBACK_AFTER);

        assert!(!normal.confirm() && !normal.expired(start + ROLLBACK_AFTER * 2));
    }

    #[test]
    fn checks_come_daily_and_sooner_after_trouble() {
        assert_eq!(wait_after(true, 0.0), CHECK_INTERVAL);
        assert_eq!(wait_after(false, 0.0), RETRY_INTERVAL);
        assert_eq!(wait_after(true, 1.0), CHECK_INTERVAL + CHECK_JITTER);
    }
}
