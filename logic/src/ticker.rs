//! The once-a-second bookkeeping: speeds for the graph, the month and day counters, the traffic-limit pause.

use std::time::{Duration, Instant};

use tokio::time::MissedTickBehavior;

use crate::{
    model::Tick,
    store::Store,
    supervisor::Shared,
    traffic::Budget,
};

const TICK: Duration = Duration::from_secs(1);

pub struct Ticker<S: Store> {
    shared: Shared,
    budget: Budget<S>,
    last_totals: (u64, u64),
    last_at: Instant,
}

impl<S: Store> Ticker<S> {
    /// `now_unix` is only for the first pause evaluation: a node that is over its monthly limit must refuse opens from
    /// the very first second after a reboot, not after the first tick.
    pub fn new(shared: Shared, budget: Budget<S>, now_unix: u64, now: Instant) -> Self {
        shared.gate.set_month_bytes(budget.month_bytes());
        shared.refresh_pause(now_unix);

        Self {
            last_totals: shared.traffic.totals(),
            last_at: now,
            shared,
            budget,
        }
    }

    pub fn tick(&mut self, now_unix: u64, now: Instant) {
        let (down, up) = self.shared.traffic.totals();
        let (down_bytes, up_bytes) = (down - self.last_totals.0, up - self.last_totals.1);

        if let Err(error) = self.budget.record(now_unix, down_bytes + up_bytes, now) {
            log::warn!("could not save the traffic counter: {error}");
        }

        // A new calendar month starts from zero here, which also lifts a traffic-limit pause.
        self.shared.gate.set_month_bytes(self.budget.month_bytes());
        self.shared.refresh_pause(now_unix);
        self.shared.model.tick(Tick {
            down_bytes,
            up_bytes,
            elapsed: now.saturating_duration_since(self.last_at),
            connections: self.shared.traffic.active(),
            today_bytes: self.budget.today_bytes(),
            month_bytes: self.budget.month_bytes(),
            month_limit_bytes: self.shared.gate.limits().month_bytes(),
        });
        self.last_totals = (down, up);
        self.last_at = now;
    }

    /// Ticks for ever; `unix_now` is the wall clock (valid only after the first SNTP synchronisation).
    pub async fn run(mut self, unix_now: fn() -> u64) {
        let mut interval = tokio::time::interval(TICK);

        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            self.tick(unix_now(), Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        gate::Limits,
        memory::{MemoryGuard, DEFAULT_FLOOR},
        model::{PauseReason, Status},
        store::MemoryStore,
        traffic::Direction,
    };

    /// 2026-12-01T00:00:00Z.
    const DECEMBER: u64 = 1_796_083_200;

    #[test]
    fn reaching_the_monthly_limit_pauses_until_the_next_month_starts() {
        // A 1 MB limit; the pause shows while online and ends by itself with the new calendar month (UTC).
        let start = Instant::now();
        let shared = Shared::new(
            Limits {
                month_mb: 1,
                rate_kbit: 0,
            },
            MemoryGuard::new(Default::default, DEFAULT_FLOOR),
            start,
        );
        let mut ticker = Ticker::new(
            shared.clone(),
            Budget::load(MemoryStore::default(), DECEMBER - 100, start),
            DECEMBER - 100,
            start,
        );

        shared.model.set_status(Status::Online);
        ticker.tick(DECEMBER - 100, start + Duration::from_secs(1));
        assert_eq!(shared.model.status(start), Status::Online);

        shared.traffic.add(Direction::Up, 1_000_000);
        ticker.tick(DECEMBER - 99, start + Duration::from_secs(2));

        let paused = Status::Paused(PauseReason::TrafficLimit {
            resume_at_unix: DECEMBER,
        });

        assert_eq!(shared.model.status(start), paused);
        assert!(shared.gate.current().is_some(), "the running pipes are told to stop");

        // Still the same month a second later; then the first second of December.
        ticker.tick(DECEMBER - 1, start + Duration::from_secs(3));
        assert_eq!(shared.model.status(start), paused);

        ticker.tick(DECEMBER, start + Duration::from_secs(4));
        assert_eq!(shared.model.status(start), Status::Online);
        assert_eq!(shared.gate.current(), None);
        assert_eq!(shared.model.snapshot(start).month_bytes, 0);
    }
}
