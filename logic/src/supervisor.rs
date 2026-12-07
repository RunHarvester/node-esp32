//! Keeps the tunnel up and reacts to what the gateway and the API server say; the twin of `rh-node-core`'s runner
//! (`keep_tunnel_up`, `connect`, `stop`, `shutdown_state`) for a node that has no screen to ask the owner.
//!
//! One `step` is one attempt: connect, then serve until the tunnel ends. It returns how long to wait before the next
//! one, or that the node stopped for a reason only the owner can clear (a new pairing, a resume).

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::FutureExt;
use rh_tunnel_protocol::{Session, ShutdownReason};
use tokio::sync::Notify;

use crate::{
    account::Account,
    api::{check_gateway_url, Api},
    backoff::backoff_delay,
    dns::Resolver,
    gate::{Gate, Limits},
    memory::MemoryGuard,
    model::{Model, Status},
    relay::Relay,
    store::{Store, NODE_ID},
    traffic::Traffic,
    tunnel::{self, ConnectError, Dialer, TunnelEnd, DEAD_PEER_TIMEOUT, MAX_STREAMS},
    udp::{UdpAssociations, UdpLimits},
    Error, PLATFORM,
};

/// How long the node waits after the server rejected a live sign-in for the second time in a row. Every rejected
/// attempt spends one rotation of the refresh token, so retrying every minute would never stop; ten minutes bound it
/// to six a hour and still heal by themselves once the server is fixed, which matters for a headless device.
pub const REJECTED_PAUSE: Duration = Duration::from_secs(600);

/// The effects of reacting that belong to the platform.
pub trait Hooks {
    /// The gateway wants a newer version; the OTA check starts here.
    fn check_ota(&self);
    /// The gateway says the clock is off; restart the SNTP synchronisation.
    fn resync_time(&self);
    /// The tunnel is up (a good moment to look up the exit address).
    fn tunnel_up(&self);
}

/// State shared between the supervisor, the ticker, the serial commands and the screen.
#[derive(Clone)]
pub struct Shared {
    pub gate: Arc<Gate>,
    pub traffic: Arc<Traffic>,
    pub memory: Arc<MemoryGuard>,
    /// DNS of every relayed connection and datagram: the board's DoH resolver, set by the firmware, or the system's.
    pub resolver: Arc<Resolver>,
    /// The open UDP associations against the limits of this chip; the firmware replaces it with limits that know its PSRAM.
    pub udp: Arc<UdpAssociations>,
    pub model: Arc<Model>,
    /// Ends the wait of a stopped node or a long backoff (`provision`, `resume`).
    pub wake: Arc<Notify>,
    /// The address of the node's network changed or went away (the PPP link of the LTE modem): the
    /// connections bound to the old address are dead, so a running tunnel ends at once and a waiting backoff is cut
    /// short. Unlike `wake` it never starts a stopped node.
    pub link: Arc<Notify>,
}

impl Shared {
    pub fn new(limits: Limits, memory: MemoryGuard, now: Instant) -> Self {
        Self {
            gate: Arc::new(Gate::new(limits)),
            traffic: Arc::new(Traffic::default()),
            memory: Arc::new(memory),
            resolver: Arc::new(Resolver::system()),
            udp: Arc::new(UdpAssociations::new(UdpLimits::BUILD)),
            model: Arc::new(Model::new(MAX_STREAMS, now)),
            wake: Arc::new(Notify::new()),
            link: Arc::new(Notify::new()),
        }
    }

    pub fn relay(&self) -> Relay {
        Relay {
            gate: self.gate.clone(),
            traffic: self.traffic.clone(),
            memory: self.memory.clone(),
            resolver: self.resolver.clone(),
            udp: self.udp.clone(),
        }
    }

    /// What the `pause` / `resume` commands and the long press of the button do.
    pub fn set_manual_pause(&self, paused: bool, now_unix: u64) {
        self.gate.set_manual_pause(paused);
        self.refresh_pause(now_unix);

        if !paused {
            self.wake.notify_one();
        }
    }

    /// Re-evaluates the pause (manual, traffic limit) and tells the model.
    pub fn refresh_pause(&self, now_unix: u64) {
        self.model.set_pause(self.gate.evaluate(now_unix));
    }
}

/// Why a connection attempt did not produce a tunnel.
enum Attempt {
    /// The state the node stays in until the owner acts.
    Stop(Status),
    Retry(String),
    /// The server keeps answering 401/400 although the refresh token works (and was not erased).
    Rejected,
    ClockSkew,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Try again after this long.
    Retry(Duration),
    /// Stopped: waits for the owner (see [`Supervisor::run`]).
    Stopped,
}

#[derive(Default)]
struct Failures {
    /// Consecutive failed attempts, for the backoff.
    attempts: u32,
    /// Consecutive attempts the server rejected with a live sign-in.
    rejected: u32,
}

pub struct Supervisor<S: Store, A: Api, D: Dialer, H: Hooks> {
    pub account: Arc<Account<S, A>>,
    dialer: D,
    hooks: H,
    shared: Shared,
    name: String,
    app_version: &'static str,
    jitter: fn() -> f64,
    failures: Mutex<Failures>,
}

impl<S: Store, A: Api, D: Dialer, H: Hooks> Supervisor<S, A, D, H> {
    pub fn new(
        account: Arc<Account<S, A>>,
        dialer: D,
        hooks: H,
        shared: Shared,
        name: String,
        app_version: &'static str,
        jitter: fn() -> f64,
    ) -> Self {
        Self {
            account,
            dialer,
            hooks,
            shared,
            name,
            app_version,
            jitter,
            failures: Mutex::default(),
        }
    }

    /// Runs for ever: network trouble backs off, a stop waits for `wake`.
    pub async fn run(&self) {
        loop {
            match self.step().await {
                Step::Retry(delay) => {
                    self.forget_stale_wake();

                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = self.shared.wake.notified() => {}
                        () = self.shared.link.notified() => {}
                    }
                }
                Step::Stopped => {
                    self.forget_stale_wake();
                    self.shared.wake.notified().await;

                    *self.failures.lock().expect("failures lock") = Failures::default();
                }
            }
        }
    }

    /// `resume` or `provision` while the node is online leave a wake-up behind; honouring it later (after a `Replaced`
    /// shutdown, say) would reconnect on its own and push the other device out again. Only an action of the owner after
    /// the node stopped counts.
    fn forget_stale_wake(&self) {
        let _ = self.shared.wake.notified().now_or_never();
    }

    pub async fn step(&self) -> Step {
        let model = &self.shared.model;

        if !self.account.is_signed_in().unwrap_or(false) {
            model.set_status(Status::SignedOut);
            return Step::Stopped;
        }

        model.set_status(Status::Connecting);

        // Only a change of the address since this attempt began counts; an older one is already dealt with.
        let _ = self.shared.link.notified().now_or_never();

        let attempt = match self.connect().await {
            Ok(session) => {
                *self.failures.lock().expect("failures lock") = Failures::default();
                model.set_status(Status::Online);
                log::info!("tunnel online");
                self.hooks.tunnel_up();

                let end = tokio::select! {
                    end = tunnel::serve(session, self.shared.relay(), DEAD_PEER_TIMEOUT) => end,
                    () = self.shared.link.notified() => {
                        log::info!("the network address changed; dropping the tunnel");
                        TunnelEnd::Dropped
                    }
                };

                match end {
                    TunnelEnd::Dropped => {
                        log::info!("tunnel dropped; reconnecting");
                        Attempt::Retry("tunnel dropped".into())
                    }
                    TunnelEnd::Shutdown(reason) => {
                        log::info!("the gateway closed the tunnel: {reason:?}");
                        model.set_shutdown(reason);
                        return self.stop(shutdown_state(reason));
                    }
                }
            }
            Err(Attempt::Stop(status)) => return self.stop(status),
            Err(attempt) => attempt,
        };

        let delay = self.backoff(attempt);
        let attempt_number = self.failures.lock().expect("failures lock").attempts;

        log::warn!("retry #{attempt_number} in {:.1}s", delay.as_secs_f32());
        model.set_unreachable(attempt_number, delay, Instant::now());

        Step::Retry(delay)
    }

    fn backoff(&self, attempt: Attempt) -> Duration {
        let mut failures = self.failures.lock().expect("failures lock");
        let backoff = backoff_delay(failures.attempts, (self.jitter)());

        failures.attempts = failures.attempts.saturating_add(1);

        match attempt {
            Attempt::Rejected => {
                failures.rejected += 1;
                log::warn!(
                    "the API server keeps rejecting the sign-in (rejection {})",
                    failures.rejected
                );

                if failures.rejected >= 2 {
                    REJECTED_PAUSE
                } else {
                    backoff
                }
            }
            Attempt::ClockSkew => {
                log::warn!("the gateway says the clock is off; synchronising the time again");
                self.hooks.resync_time();
                backoff
            }
            Attempt::Retry(reason) => {
                log::warn!("gateway unreachable ({reason})");
                backoff
            }
            Attempt::Stop(_) => backoff,
        }
    }

    async fn connect(&self) -> Result<Session, Attempt> {
        let account = &*self.account;
        let config = account.gateway_config().map_err(|error| self.attempt(error))?;

        if below_minimum(self.app_version, config.min_version.as_deref()) {
            return Err(Attempt::Stop(Status::UpdateRequired));
        }

        // Credentials only go to TLS gateways (or, with `dev-insecure`, private LAN ones).
        check_gateway_url(&config.gateway_url).map_err(|error| Attempt::Retry(error.to_string()))?;
        log::info!(
            "node/config: gateway {} (min version {})",
            config.gateway_url,
            config.min_version.as_deref().unwrap_or("-")
        );

        let known = account.store().get(NODE_ID).ok().flatten().is_some();
        let node_id = account
            .ensure_device(&self.name, self.app_version)
            .map_err(|error| self.attempt(error))?;

        if !known {
            log::info!(
                "device registered: node id {node_id}, name {}, platform {PLATFORM}",
                self.name
            );
        }

        let key = account.device_key().map_err(|error| self.attempt(error))?;
        let token = account.access_token().map_err(|error| self.attempt(error))?;

        match self.dialer.dial(&config.gateway_url, &token, &node_id, &key).await {
            Err(ConnectError::Unauthorized) => {
                // An expired access token is the common case: refresh once and try again.
                let token = account.refresh().map_err(|error| self.attempt(error))?;

                self.dialer
                    .dial(&config.gateway_url, &token, &node_id, &key)
                    .await
                    .map_err(Attempt::from)
            }
            other => other.map_err(Attempt::from),
        }
    }

    fn attempt(&self, error: Error) -> Attempt {
        match error {
            Error::NotProvisioned => Attempt::Stop(Status::SignedOut),
            // A refresh the server refused erased the token: the sign-in is lost.
            Error::SignedOut if !self.account.is_signed_in().unwrap_or(true) => Attempt::Stop(Status::SignedOut),
            Error::SignedOut => Attempt::Rejected,
            other => Attempt::Retry(other.to_string()),
        }
    }

    /// Terminal states of `rh-node-core`'s runner, plus what this node has to do about them.
    fn stop(&self, status: Status) -> Step {
        let erased = match &status {
            // Without a refresh token nothing reconnects, even after a restart, until a new pairing.
            Status::SignedOut => self.account.forget_sign_in(),
            // The device was revoked: its sign-in and key are of no use any more.
            Status::Revoked => self.account.forget_device(),
            Status::UpdateRequired => {
                self.hooks.check_ota();
                Ok(())
            }
            _ => Ok(()),
        };

        if let Err(error) = erased {
            log::warn!("could not erase the credentials: {error}");
        }

        log::info!("stopped: {}", status.describe());
        self.shared.model.set_status(status);

        Step::Stopped
    }
}

impl From<ConnectError> for Attempt {
    fn from(error: ConnectError) -> Self {
        match error {
            // The one refresh already happened: a second 401 means the server rejects a working sign-in.
            ConnectError::Unauthorized => Self::Rejected,
            ConnectError::Revoked => Self::Stop(Status::Revoked),
            ConnectError::UpdateRequired => Self::Stop(Status::UpdateRequired),
            ConnectError::ClockSkew => Self::ClockSkew,
            ConnectError::Unreachable(reason) => Self::Retry(reason),
        }
    }
}

/// What each reason of a gateway `Shutdown` means, as in `rh-node-core`.
fn shutdown_state(reason: ShutdownReason) -> Status {
    match reason {
        ShutdownReason::AccessRevoked => Status::Revoked,
        ShutdownReason::UpdateRequired => Status::UpdateRequired,
        ShutdownReason::Replaced => Status::Replaced,
    }
}

fn below_minimum(current: &str, minimum: Option<&str>) -> bool {
    let parse = |text: &str| semver::Version::parse(text).ok();

    matches!((parse(current), minimum.and_then(parse)), (Some(current), Some(minimum)) if current < minimum)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicU32, Ordering},
    };

    use rh_tunnel_protocol::{open::write_frame, GatewayFrame};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    use super::*;
    use crate::{
        api::{Device, DeviceRegistration, GatewayConfig, TokenSet},
        memory::DEFAULT_FLOOR,
        store::{MemoryStore, DEVICE_KEY, NODE_ID, REFRESH_TOKEN},
        Result,
    };

    const VERSION: &str = "1.2.3";

    #[derive(Default)]
    struct Server {
        refresh_calls: u32,
        /// Refreshes after this many succeed answer 401/400, as after the owner revoked the grant.
        refresh_works_for: Option<u32>,
        min_version: Option<String>,
    }

    /// The API server in memory: a rotating refresh token.
    #[derive(Clone, Default)]
    struct FakeApi(Arc<Mutex<Server>>);

    impl Api for FakeApi {
        fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
            let mut server = self.0.lock().unwrap();

            if server
                .refresh_works_for
                .is_some_and(|works| server.refresh_calls >= works)
            {
                return Err(Error::SignedOut);
            }

            assert!(refresh_token.starts_with("refresh-"));
            server.refresh_calls += 1;

            Ok(TokenSet {
                access_token: format!("access-{}", server.refresh_calls),
                refresh_token: format!("refresh-{}", server.refresh_calls),
                expires_in: 900,
            })
        }

        fn gateway_config(&self, _: &str) -> Result<GatewayConfig> {
            Ok(GatewayConfig {
                gateway_url: "wss://gateway.example.com".into(),
                min_version: self.0.lock().unwrap().min_version.clone(),
                account: None,
            })
        }

        fn register_device(&self, _: &str, registration: &DeviceRegistration) -> Result<Device> {
            Ok(Device {
                id: "node-1".into(),
                name: registration.name.clone(),
                status: "active".into(),
            })
        }

        fn revoke(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    /// Answers each dial from a script and remembers the access tokens it was given.
    #[derive(Default)]
    struct ScriptedDialer {
        script: Mutex<VecDeque<std::result::Result<Session, ConnectError>>>,
        tokens: Mutex<Vec<String>>,
    }

    impl Dialer for Arc<ScriptedDialer> {
        async fn dial(
            &self,
            _: &str,
            access_token: &str,
            _: &str,
            _: &rh_tunnel_protocol::NodeKey,
        ) -> std::result::Result<Session, ConnectError> {
            self.tokens.lock().unwrap().push(access_token.to_owned());
            self.script.lock().unwrap().pop_front().expect("unexpected dial")
        }
    }

    #[derive(Clone, Default)]
    struct Counting(Arc<[AtomicU32; 3]>);

    impl Hooks for Counting {
        fn check_ota(&self) {
            self.0[0].fetch_add(1, Ordering::Relaxed);
        }

        fn resync_time(&self) {
            self.0[1].fetch_add(1, Ordering::Relaxed);
        }

        fn tunnel_up(&self) {
            self.0[2].fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Counting {
        fn ota(&self) -> u32 {
            self.0[0].load(Ordering::Relaxed)
        }

        fn resyncs(&self) -> u32 {
            self.0[1].load(Ordering::Relaxed)
        }

        fn tunnel_ups(&self) -> u32 {
            self.0[2].load(Ordering::Relaxed)
        }
    }

    struct Rig {
        supervisor: Supervisor<Arc<MemoryStore>, FakeApi, Arc<ScriptedDialer>, Counting>,
        store: Arc<MemoryStore>,
        server: Arc<Mutex<Server>>,
        dialer: Arc<ScriptedDialer>,
        hooks: Counting,
        /// Keeps the fake gateways of scripted sessions alive.
        gateways: Vec<tokio::task::JoinHandle<()>>,
        /// The yamux drivers of the quiet sessions: (node side, gateway side).
        drivers: Vec<(tokio::task::AbortHandle, tokio::task::AbortHandle)>,
    }

    fn rig() -> Rig {
        let store = Arc::new(MemoryStore::default());
        let api = FakeApi::default();
        let dialer = Arc::new(ScriptedDialer::default());
        let hooks = Counting::default();
        let shared = Shared::new(
            Limits::default(),
            MemoryGuard::new(Default::default, DEFAULT_FLOOR),
            Instant::now(),
        );

        store.set(REFRESH_TOKEN, "refresh-0").unwrap();

        Rig {
            supervisor: Supervisor::new(
                Arc::new(Account::new(store.clone(), api.clone())),
                dialer.clone(),
                hooks.clone(),
                shared,
                "NerdMiner-TEST".into(),
                VERSION,
                || 0.0,
            ),
            store,
            server: api.0,
            dialer,
            hooks,
            gateways: Vec::new(),
            drivers: Vec::new(),
        }
    }

    impl Rig {
        fn script(&self, outcome: std::result::Result<Session, ConnectError>) {
            self.dialer.script.lock().unwrap().push_back(outcome);
        }

        fn status(&self) -> Status {
            self.supervisor.shared.model.status(Instant::now())
        }

        /// A session whose gateway immediately sends `Shutdown { reason }` on a new stream.
        fn shutdown_session(&mut self, reason: ShutdownReason) -> Session {
            let (node_io, gateway_io) = tokio::io::duplex(64 * 1024);
            let gateway = Session::server(gateway_io.compat());

            self.gateways.push(tokio::spawn(async move {
                let mut stream = gateway.opener.open().await.unwrap();

                write_frame(&mut stream, &GatewayFrame::Shutdown { reason })
                    .await
                    .unwrap();
                // The node ends the session on seeing it; keep the gateway side up until then.
                let _gateway = gateway;

                std::future::pending::<()>().await;
            }));

            Session::client_with(node_io.compat(), Default::default())
        }

        /// A session whose gateway never says anything: the tunnel stays up until the node ends it.
        fn quiet_session(&mut self) -> Session {
            let (node_io, gateway_io) = tokio::io::duplex(64 * 1024);
            let gateway = Session::server(gateway_io.compat());
            let node = Session::client_with(node_io.compat(), Default::default());

            self.drivers
                .push((node.driver.abort_handle(), gateway.driver.abort_handle()));
            self.gateways.push(tokio::spawn(async move {
                let _gateway = gateway;

                std::future::pending::<()>().await;
            }));

            node
        }

        fn signed_in(&self) -> bool {
            self.store.get(REFRESH_TOKEN).unwrap().is_some()
        }
    }

    #[tokio::test]
    async fn a_401_on_the_upgrade_refreshes_once_and_retries_with_the_new_token() {
        let mut rig = rig();
        let session = rig.shutdown_session(ShutdownReason::Replaced);

        rig.script(Err(ConnectError::Unauthorized));
        rig.script(Ok(session));

        assert_eq!(rig.supervisor.step().await, Step::Stopped);
        // The first token came from the first refresh; the 401 caused exactly one more.
        assert_eq!(*rig.dialer.tokens.lock().unwrap(), ["access-1", "access-2"]);
        assert_eq!(rig.server.lock().unwrap().refresh_calls, 2);
        assert_eq!(rig.store.get(REFRESH_TOKEN).unwrap().as_deref(), Some("refresh-2"));
    }

    #[tokio::test]
    async fn a_rejected_refresh_erases_the_sign_in() {
        // The refresh after the 401 is refused, so the sign-in is lost for good.
        let rig = rig();

        rig.server.lock().unwrap().refresh_works_for = Some(1);
        rig.script(Err(ConnectError::Unauthorized));

        assert_eq!(rig.supervisor.step().await, Step::Stopped);
        assert_eq!(rig.status(), Status::SignedOut);
        assert!(!rig.signed_in());
        // The device key stays: after a new pairing the same node comes back.
        assert!(rig.store.get(DEVICE_KEY).unwrap().is_some());
        // Nothing to connect with: the next step does not even dial.
        assert_eq!(rig.supervisor.step().await, Step::Stopped);
    }

    #[tokio::test]
    async fn a_403_erases_the_tokens_and_the_key() {
        let rig = rig();

        rig.script(Err(ConnectError::Revoked));

        assert_eq!(rig.supervisor.step().await, Step::Stopped);
        assert_eq!(rig.status(), Status::Revoked);
        assert!(!rig.signed_in());
        assert!(rig.store.get(DEVICE_KEY).unwrap().is_none());
        assert!(rig.store.get(NODE_ID).unwrap().is_none());
    }

    #[tokio::test]
    async fn an_outdated_version_asks_for_an_update_check() {
        // The 426 refusal, the server's minimum version and the gateway's shutdown all lead there.
        let mut rig = rig();

        rig.script(Err(ConnectError::UpdateRequired));
        assert_eq!(rig.supervisor.step().await, Step::Stopped);
        assert_eq!((rig.status(), rig.hooks.ota()), (Status::UpdateRequired, 1));

        rig.server.lock().unwrap().min_version = Some("99.0.0".into());
        assert_eq!(rig.supervisor.step().await, Step::Stopped);
        assert_eq!(rig.hooks.ota(), 2);

        rig.server.lock().unwrap().min_version = None;
        let session = rig.shutdown_session(ShutdownReason::UpdateRequired);

        rig.script(Ok(session));
        assert_eq!(rig.supervisor.step().await, Step::Stopped);
        assert_eq!(rig.hooks.ota(), 3);
        // The sign-in is fine and stays.
        assert!(rig.signed_in());
    }

    #[tokio::test]
    async fn every_shutdown_reason_does_what_rh_node_core_does() {
        // Access revoked -> revoked (credentials gone), update required -> update required, replaced ->
        // replaced (credentials stay, no reconnect); the reason is kept in the model.
        for (reason, status, keeps_credentials) in [
            (ShutdownReason::AccessRevoked, Status::Revoked, false),
            (ShutdownReason::UpdateRequired, Status::UpdateRequired, true),
            (ShutdownReason::Replaced, Status::Replaced, true),
        ] {
            let mut rig = rig();
            let session = rig.shutdown_session(reason);

            rig.script(Ok(session));

            assert_eq!(rig.supervisor.step().await, Step::Stopped, "{reason:?}");
            assert_eq!(rig.status(), status, "{reason:?}");
            assert_eq!(rig.signed_in(), keeps_credentials, "{reason:?}");
            assert_eq!(
                rig.store.get(DEVICE_KEY).unwrap().is_some(),
                keeps_credentials,
                "{reason:?}"
            );
            assert_eq!(
                rig.supervisor.shared.model.snapshot(Instant::now()).last_shutdown,
                Some(reason)
            );
        }
    }

    #[tokio::test]
    async fn clock_skew_resyncs_the_time_and_retries_with_backoff() {
        let rig = rig();

        rig.script(Err(ConnectError::ClockSkew));

        assert_eq!(rig.supervisor.step().await, Step::Retry(Duration::from_millis(500)));
        assert_eq!(rig.hooks.resyncs(), 1);
        assert!(rig.signed_in());
    }

    #[tokio::test]
    async fn an_unreachable_gateway_shows_a_countdown_and_backs_off() {
        // Any dropped connection takes this path.
        let rig = rig();

        for expected in [500, 1000, 2000] {
            rig.script(Err(ConnectError::Unreachable("no route".into())));
            assert_eq!(
                rig.supervisor.step().await,
                Step::Retry(Duration::from_millis(expected))
            );
        }

        match rig.status() {
            Status::GatewayUnreachable { attempt, retry_in } => {
                assert_eq!(attempt, 3);
                assert!(retry_in <= Duration::from_secs(2) && retry_in > Duration::ZERO);
            }
            other => panic!("unexpected status {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_live_sign_in_rejected_twice_backs_off_for_ten_minutes() {
        // The server answers 401 on the upgrade even after a successful refresh: the token is not erased, so this
        // is not "signed out", but retrying every minute would rotate the refresh token for ever.
        let rig = rig();

        for _ in 0..2 {
            rig.script(Err(ConnectError::Unauthorized));
            rig.script(Err(ConnectError::Unauthorized));
        }

        assert_eq!(rig.supervisor.step().await, Step::Retry(Duration::from_millis(500)));
        assert_eq!(rig.supervisor.step().await, Step::Retry(REJECTED_PAUSE));
        assert!(rig.signed_in());
    }

    #[tokio::test]
    async fn a_new_address_from_the_operator_drops_the_tunnel_and_reconnects_at_once() {
        // The PPP link of the LTE modem got another address, so the connections of the old one are
        // dead. The tunnel ends now, not after the dead-peer timeout, and the node reconnects (and looks up its exit
        // address again, which `tunnel_up` triggers) without waiting for the backoff.
        let mut rig = rig();
        let quiet = rig.quiet_session();
        let second = rig.shutdown_session(ShutdownReason::Replaced);
        let link = rig.supervisor.shared.link.clone();

        rig.script(Ok(quiet));
        rig.script(Ok(second));

        // An old change from before the attempt (a stale permit) must not drop the fresh tunnel.
        link.notify_one();

        let step = tokio::time::timeout(Duration::from_secs(5), async {
            let first = rig.supervisor.step();

            tokio::pin!(first);

            tokio::select! {
                step = &mut first => panic!("the tunnel ended by itself: {step:?}"),
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
            }

            assert_eq!(rig.status(), Status::Online, "the stale change did not drop the tunnel");
            link.notify_one();
            first.await
        })
        .await
        .expect("a changed address must end the tunnel well before the dead-peer timeout");

        assert!(matches!(step, Step::Retry(_)), "{step:?}");
        assert_eq!(rig.hooks.tunnel_ups(), 1);

        // The cancelled tunnel is really gone: its yamux driver ended (a dropped JoinHandle would only detach it, and
        // the socket to the gateway, and every relayed connection, would live on and eat lwIP's 32 sockets), and the
        // gateway's end saw the connection close.
        let (node_driver, gateway_driver) = rig.drivers[0].clone();

        tokio::time::timeout(Duration::from_secs(2), async {
            while !(node_driver.is_finished() && gateway_driver.is_finished()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the old session's driver and the gateway's side must both be finished");

        // The backoff sleeps; the address coming back cuts it short and the second dial happens.
        let run = rig.supervisor.run();

        tokio::pin!(run);

        link.notify_one();

        tokio::select! {
            () = &mut run => unreachable!("run never ends"),
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }

        assert_eq!(rig.dialer.tokens.lock().unwrap().len(), 2, "reconnected");
        assert_eq!(
            rig.hooks.tunnel_ups(),
            2,
            "online again, so the exit address is looked up again"
        );
        assert_eq!(rig.status(), Status::Replaced);
    }

    #[tokio::test]
    async fn a_resume_while_online_does_not_wake_a_node_the_gateway_replaced() {
        // `resume` / `provision` in the middle of a good tunnel leave a wake-up behind. After `Replaced` the node must
        // stay stopped until the owner acts again, or it would reconnect and push the other device out.
        let mut rig = rig();
        let session = rig.shutdown_session(ShutdownReason::Replaced);

        rig.script(Ok(session));
        rig.supervisor.shared.wake.notify_one();

        let run = rig.supervisor.run();

        tokio::pin!(run);

        tokio::select! {
            () = &mut run => unreachable!("run never ends"),
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }

        assert_eq!(rig.status(), Status::Replaced);
        assert_eq!(rig.dialer.tokens.lock().unwrap().len(), 1, "no second dial");

        // The owner's own action does wake it.
        rig.script(Err(ConnectError::Unreachable("no route".into())));
        rig.supervisor.shared.wake.notify_one();

        tokio::select! {
            () = &mut run => unreachable!("run never ends"),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }

        assert_eq!(rig.dialer.tokens.lock().unwrap().len(), 2);
        assert!(matches!(rig.status(), Status::GatewayUnreachable { attempt: 1, .. }));
    }
}
