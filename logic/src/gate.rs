//! Decides from the owner's limits whether the node may carry traffic right now and paces what it
//! carries. The limits are local settings: `limits` over serial now, the portal later.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

use tokio::sync::watch;

use crate::{
    bandwidth::Bandwidth,
    model::PauseReason,
    store::{Store, LIMIT_MONTH_MB, LIMIT_RATE_KBPS},
    traffic::{next_month_start, Direction},
    Result,
};

/// The monthly limit is counted in decimal megabytes, the way mobile plans are sold.
const BYTES_PER_MB: u64 = 1_000_000;

/// The owner's settings; zero means "no limit".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub month_mb: u64,
    /// Kilobits per second, per direction.
    pub rate_kbit: u64,
}

impl Limits {
    pub fn load(store: &impl Store) -> Self {
        Self {
            month_mb: store.get_u64(LIMIT_MONTH_MB).ok().flatten().unwrap_or(0),
            rate_kbit: store.get_u64(LIMIT_RATE_KBPS).ok().flatten().unwrap_or(0),
        }
    }

    pub fn save(&self, store: &impl Store) -> Result<()> {
        store.set_u64(LIMIT_MONTH_MB, self.month_mb)?;
        store.set_u64(LIMIT_RATE_KBPS, self.rate_kbit)
    }

    pub fn month_bytes(&self) -> Option<u64> {
        (self.month_mb > 0).then(|| self.month_mb.saturating_mul(BYTES_PER_MB))
    }

    pub fn bytes_per_sec(&self) -> Option<u64> {
        (self.rate_kbit > 0).then(|| self.rate_kbit.saturating_mul(1000 / 8))
    }
}

pub struct Gate {
    limits: Mutex<Limits>,
    manual: AtomicBool,
    month_bytes: Mutex<u64>,
    reason: watch::Sender<Option<PauseReason>>,
    up: Bandwidth,
    down: Bandwidth,
}

impl Gate {
    pub fn new(limits: Limits) -> Self {
        let gate = Self {
            limits: Mutex::new(Limits::default()),
            manual: AtomicBool::new(false),
            month_bytes: Mutex::new(0),
            reason: watch::Sender::new(None),
            up: Bandwidth::default(),
            down: Bandwidth::default(),
        };

        gate.set_limits(limits);
        gate
    }

    pub fn limits(&self) -> Limits {
        *self.limits.lock().expect("limits lock")
    }

    /// Applies the new limits at once, to the pacing too (`evaluate` follows with the next tick or command).
    pub fn set_limits(&self, limits: Limits) {
        self.up.set_rate(limits.bytes_per_sec());
        self.down.set_rate(limits.bytes_per_sec());
        *self.limits.lock().expect("limits lock") = limits;
    }

    pub fn set_manual_pause(&self, paused: bool) {
        self.manual.store(paused, Ordering::Relaxed);
    }

    pub fn manual_paused(&self) -> bool {
        self.manual.load(Ordering::Relaxed)
    }

    pub fn set_month_bytes(&self, bytes: u64) {
        *self.month_bytes.lock().expect("month lock") = bytes;
    }

    /// Recomputes the pause reason for `now_unix` and notifies the running pipes when it changed.
    pub fn evaluate(&self, now_unix: u64) -> Option<PauseReason> {
        let reached = self
            .limits()
            .month_bytes()
            .is_some_and(|limit| *self.month_bytes.lock().expect("month lock") >= limit);
        let reason = if self.manual.load(Ordering::Relaxed) {
            Some(PauseReason::Manual)
        } else if reached {
            Some(PauseReason::TrafficLimit {
                resume_at_unix: next_month_start(now_unix),
            })
        } else {
            None
        };

        self.reason.send_if_modified(|current| {
            let changed = *current != reason;

            *current = reason;
            changed
        });

        reason
    }

    pub fn current(&self) -> Option<PauseReason> {
        *self.reason.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<PauseReason>> {
        self.reason.subscribe()
    }

    pub async fn throttle(&self, direction: Direction, bytes: usize) {
        match direction {
            Direction::Down => self.down.throttle(bytes).await,
            Direction::Up => self.up.throttle(bytes).await,
        }
    }
}
