//! What the screen observes. Volumes and states only: no target host or address ever appears here.

use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

use rh_tunnel_protocol::ShutdownReason;

use crate::exit_ip::ExitAddress;

/// Seconds of speed history kept for the graph.
pub const HISTORY_SECS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// The owner paused the node (button or `pause`).
    Manual,
    /// The monthly traffic limit is reached; traffic resumes when the next calendar month (UTC) starts.
    TrafficLimit { resume_at_unix: u64 },
}

/// Mirrors `rh_node_core::NodeState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No sign-in on the device: it waits for the pairing.
    SignedOut,
    Connecting,
    Online,
    /// The tunnel stays up; every open is refused as unavailable until the reason clears.
    Paused(PauseReason),
    /// The next attempt is scheduled in `retry_in`.
    GatewayUnreachable {
        attempt: u32,
        retry_in: Duration,
    },
    /// Revoked in the dashboard: the sign-in and the device key are gone, the device waits for a new pairing.
    Revoked,
    /// The gateway refuses this version; an update check was requested.
    UpdateRequired,
    /// Another connection of this node took over the tunnel.
    Replaced,
}

impl Status {
    /// One-line English text; the state is named with its reason, never only by colour.
    pub fn describe(&self) -> String {
        match self {
            Self::SignedOut => "Signed out".to_owned(),
            Self::Connecting => "Connecting".to_owned(),
            Self::Online => "Online".to_owned(),
            Self::Paused(PauseReason::Manual) => "Paused by you".to_owned(),
            Self::Paused(PauseReason::TrafficLimit { .. }) => "Traffic limit reached".to_owned(),
            Self::GatewayUnreachable { attempt, retry_in } => {
                format!("Gateway unreachable, retry #{attempt} in {}s", retry_in.as_secs())
            }
            Self::Revoked => "Access revoked".to_owned(),
            Self::UpdateRequired => "Update required".to_owned(),
            Self::Replaced => "Connected from another place".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub status: Status,
    pub exit: Option<ExitAddress>,
    /// Bytes per second in the last second: `down` arrives from the gateway, `up` goes to it.
    pub speed_down: u64,
    pub speed_up: u64,
    /// Per-second samples, oldest first, at most [`HISTORY_SECS`].
    pub history_down: Vec<u64>,
    pub history_up: Vec<u64>,
    pub connections: usize,
    pub max_connections: usize,
    pub today_bytes: u64,
    pub month_bytes: u64,
    pub month_limit_bytes: Option<u64>,
    pub uptime: Duration,
    /// Why the gateway last closed the tunnel, if it did.
    pub last_shutdown: Option<ShutdownReason>,
}

/// One-second figures the ticker feeds in.
pub struct Tick {
    pub down_bytes: u64,
    pub up_bytes: u64,
    pub elapsed: Duration,
    pub connections: usize,
    pub today_bytes: u64,
    pub month_bytes: u64,
    pub month_limit_bytes: Option<u64>,
}

struct Inner {
    connection: Status,
    retry_at: Option<Instant>,
    pause: Option<PauseReason>,
    exit: Option<ExitAddress>,
    history: VecDeque<(u64, u64)>,
    connections: usize,
    today_bytes: u64,
    month_bytes: u64,
    month_limit_bytes: Option<u64>,
    last_shutdown: Option<ShutdownReason>,
}

/// Shared by the tunnel supervisor (writes) and the screen (reads).
pub struct Model {
    started: Instant,
    max_connections: usize,
    inner: Mutex<Inner>,
}

impl Model {
    pub fn new(max_connections: usize, now: Instant) -> Self {
        Self {
            started: now,
            max_connections,
            inner: Mutex::new(Inner {
                connection: Status::Connecting,
                retry_at: None,
                pause: None,
                exit: None,
                history: VecDeque::with_capacity(HISTORY_SECS),
                connections: 0,
                today_bytes: 0,
                month_bytes: 0,
                month_limit_bytes: None,
                last_shutdown: None,
            }),
        }
    }

    pub fn set_status(&self, status: Status) {
        let mut inner = self.inner.lock().expect("model lock");

        inner.connection = status;
        inner.retry_at = None;
    }

    pub fn set_unreachable(&self, attempt: u32, delay: Duration, now: Instant) {
        let mut inner = self.inner.lock().expect("model lock");

        inner.connection = Status::GatewayUnreachable {
            attempt,
            retry_in: delay,
        };
        inner.retry_at = Some(now + delay);
    }

    pub fn set_pause(&self, pause: Option<PauseReason>) {
        self.inner.lock().expect("model lock").pause = pause;
    }

    pub fn set_exit(&self, exit: Option<ExitAddress>) {
        self.inner.lock().expect("model lock").exit = exit;
    }

    pub fn set_shutdown(&self, reason: ShutdownReason) {
        self.inner.lock().expect("model lock").last_shutdown = Some(reason);
    }

    pub fn tick(&self, tick: Tick) {
        let mut inner = self.inner.lock().expect("model lock");
        let seconds = tick.elapsed.as_secs_f64().max(0.001);
        let rate = |bytes: u64| (bytes as f64 / seconds) as u64;

        if inner.history.len() == HISTORY_SECS {
            inner.history.pop_front();
        }

        inner.history.push_back((rate(tick.down_bytes), rate(tick.up_bytes)));
        inner.connections = tick.connections;
        inner.today_bytes = tick.today_bytes;
        inner.month_bytes = tick.month_bytes;
        inner.month_limit_bytes = tick.month_limit_bytes;
    }

    /// The status shown now: a pause only matters while the tunnel is up, otherwise the connection state wins.
    pub fn status(&self, now: Instant) -> Status {
        let inner = self.inner.lock().expect("model lock");

        Self::status_of(&inner, now)
    }

    fn status_of(inner: &Inner, now: Instant) -> Status {
        match (&inner.connection, inner.pause, inner.retry_at) {
            (Status::Online, Some(reason), _) => Status::Paused(reason),
            (Status::GatewayUnreachable { attempt, .. }, _, Some(retry_at)) => Status::GatewayUnreachable {
                attempt: *attempt,
                retry_in: retry_at.saturating_duration_since(now),
            },
            (connection, _, _) => connection.clone(),
        }
    }

    pub fn snapshot(&self, now: Instant) -> Snapshot {
        let inner = self.inner.lock().expect("model lock");
        let (history_down, history_up) = inner.history.iter().copied().unzip();
        let (speed_down, speed_up) = inner.history.back().copied().unwrap_or_default();

        Snapshot {
            status: Self::status_of(&inner, now),
            exit: inner.exit.clone(),
            speed_down,
            speed_up,
            history_down,
            history_up,
            connections: inner.connections,
            max_connections: self.max_connections,
            today_bytes: inner.today_bytes,
            month_bytes: inner.month_bytes,
            month_limit_bytes: inner.month_limit_bytes,
            uptime: now.saturating_duration_since(self.started),
            last_shutdown: inner.last_shutdown,
        }
    }
}
