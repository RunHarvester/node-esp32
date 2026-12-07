//! Traffic counters. `Traffic` counts bytes and open connections for the whole run (volumes only: no host or address
//! ever reaches it). `Budget` keeps the calendar-month and calendar-day totals in the `Store`.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use crate::{
    store::{Store, BYTES_MONTH},
    Result,
};

/// Bytes between gateway and node, `Down` arriving from the gateway, `Up` going to it (as in `rh-node-core`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Down,
    Up,
}

#[derive(Debug, Default)]
pub struct Traffic {
    /// `(down, up)`; the Xtensa cores have no 64-bit atomics.
    totals: Mutex<(u64, u64)>,
    active: AtomicUsize,
}

impl Traffic {
    pub fn add(&self, direction: Direction, bytes: usize) {
        let mut totals = self.totals.lock().expect("traffic lock");

        match direction {
            Direction::Down => totals.0 += bytes as u64,
            Direction::Up => totals.1 += bytes as u64,
        }
    }

    /// `(down, up)` since boot.
    pub fn totals(&self) -> (u64, u64) {
        *self.totals.lock().expect("traffic lock")
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    /// Counts one proxied connection until the guard drops.
    pub fn start_session(&self) -> SessionGuard<'_> {
        self.active.fetch_add(1, Ordering::Relaxed);

        SessionGuard(self)
    }
}

pub struct SessionGuard<'a>(&'a Traffic);

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

const SECS_PER_DAY: u64 = 86_400;
/// Every flash write is a synchronous NVS commit on the runtime thread and wears the sector, so the counter is
/// written at most once per this long (a power cut then loses about this much traffic accounting) ...
pub const SAVE_MIN_INTERVAL: Duration = Duration::from_secs(15);
/// ... and, whenever there are unsaved bytes, at least once per this long (also after a failed write).
pub const SAVE_MAX_INTERVAL: Duration = Duration::from_secs(60);
/// Unsaved bytes that make a write worthwhile as soon as [`SAVE_MIN_INTERVAL`] allows it.
pub const SAVE_BYTES: u64 = 1024 * 1024;

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = (year - era * 400) as u64;
    let month_index = (u64::from(month) + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + u64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era as i64 - 719_468
}

/// `(year, month 1..=12)` of a day number counted from 1970-01-01.
fn month_from_days(days: i64) -> (i64, u32) {
    let days = days + 719_468;
    let era = (if days >= 0 { days } else { days - 146_096 }) / 146_097;
    let day_of_era = (days - era * 146_097) as u64;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    let year = year_of_era as i64 + era * 400;

    (if month <= 2 { year + 1 } else { year }, month)
}

/// The calendar month (UTC) a Unix time falls in.
pub fn month_of(unix: u64) -> (i64, u32) {
    month_from_days((unix / SECS_PER_DAY) as i64)
}

/// Unix time of the first second of the month after the one `unix` falls in (when the limit lifts).
pub fn next_month_start(unix: u64) -> u64 {
    let (year, month) = month_of(unix);
    let (year, month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };

    days_from_civil(year, month, 1) as u64 * SECS_PER_DAY
}

/// Calendar-month and calendar-day (UTC) byte totals, persisted as `YYYY-MM:<month bytes>:<day number>:<day bytes>`.
pub struct Budget<S: Store> {
    store: S,
    month: (i64, u32),
    month_bytes: u64,
    day: u64,
    day_bytes: u64,
    unsaved: u64,
    saved_at: Instant,
}

impl<S: Store> Budget<S> {
    /// Reads the stored totals; a stored month or day that is not the current one counts as zero.
    pub fn load(store: S, now_unix: u64, now: Instant) -> Self {
        let mut budget = Self {
            month: month_of(now_unix),
            month_bytes: 0,
            day: now_unix / SECS_PER_DAY,
            day_bytes: 0,
            unsaved: 0,
            saved_at: now,
            store,
        };

        if let Some((month, month_bytes, day, day_bytes)) = budget.stored() {
            if month == budget.month {
                budget.month_bytes = month_bytes;

                if day == budget.day {
                    budget.day_bytes = day_bytes;
                }
            }
        }

        budget
    }

    fn stored(&self) -> Option<((i64, u32), u64, u64, u64)> {
        let value = self.store.get(BYTES_MONTH).ok().flatten()?;
        let mut parts = value.split(':');
        let (year, month) = parts.next()?.split_once('-')?;

        Some((
            (year.parse().ok()?, month.parse().ok()?),
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ))
    }

    pub fn month_bytes(&self) -> u64 {
        self.month_bytes
    }

    pub fn today_bytes(&self) -> u64 {
        self.day_bytes
    }

    /// Adds `bytes` moved since the last call. A new month or day starts from zero first (and that is written at
    /// once); otherwise the store is written per [`SAVE_MIN_INTERVAL`], [`SAVE_MAX_INTERVAL`] and [`SAVE_BYTES`].
    pub fn record(&mut self, now_unix: u64, bytes: u64, now: Instant) -> Result<()> {
        let month = month_of(now_unix);
        let day = now_unix / SECS_PER_DAY;
        let rolled = month != self.month || day != self.day;

        if month != self.month {
            self.month = month;
            self.month_bytes = 0;
        }

        if day != self.day {
            self.day = day;
            self.day_bytes = 0;
        }

        self.month_bytes += bytes;
        self.day_bytes += bytes;
        self.unsaved += bytes;

        let since_save = now.saturating_duration_since(self.saved_at);

        if rolled
            || (self.unsaved >= SAVE_BYTES && since_save >= SAVE_MIN_INTERVAL)
            || (self.unsaved > 0 && since_save >= SAVE_MAX_INTERVAL)
        {
            self.flush(now)?;
        }

        Ok(())
    }

    pub fn flush(&mut self, now: Instant) -> Result<()> {
        let (year, month) = self.month;

        // A refused write counts as an attempt: the next one waits for the intervals again instead of coming every tick.
        self.saved_at = now;
        self.store.set(
            BYTES_MONTH,
            &format!("{year}-{month:02}:{}:{}:{}", self.month_bytes, self.day, self.day_bytes),
        )?;
        self.unsaved = 0;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::store::MemoryStore;

    /// 2026-11-30T23:59:00Z.
    const END_OF_NOVEMBER: u64 = 1_796_083_200 - 60;
    /// 2026-12-01T00:00:00Z.
    const DECEMBER: u64 = 1_796_083_200;

    /// Counts `set` calls: the flash writes.
    struct CountingStore {
        inner: MemoryStore,
        writes: Cell<u32>,
    }

    impl Store for &CountingStore {
        fn get(&self, key: &str) -> Result<Option<String>> {
            self.inner.get(key)
        }

        fn set(&self, key: &str, value: &str) -> Result<()> {
            self.writes.set(self.writes.get() + 1);
            self.inner.set(key, value)
        }

        fn delete(&self, key: &str) -> Result<()> {
            self.inner.delete(key)
        }

        fn erase_all(&self) -> Result<()> {
            self.inner.erase_all()
        }
    }

    fn counting() -> CountingStore {
        CountingStore {
            inner: MemoryStore::default(),
            writes: Cell::new(0),
        }
    }

    #[test]
    fn calendar_month_math_covers_year_end_and_leap_years() {
        assert_eq!(month_of(DECEMBER - 1), (2026, 11));
        assert_eq!(month_of(DECEMBER), (2026, 12));
        assert_eq!(next_month_start(END_OF_NOVEMBER), DECEMBER);
        // December rolls into January of the next year; February of a leap year has 29 days.
        assert_eq!(next_month_start(DECEMBER + 86_400), 1_798_761_600);
        assert_eq!(month_of(1_798_761_600), (2027, 1));
        assert_eq!(next_month_start(1_709_251_200 - 1), 1_709_251_200);
        assert_eq!(month_of(1_709_251_200), (2024, 3));
    }

    #[test]
    fn month_counter_is_saved_sparingly_and_rolls_over_with_the_calendar_month() {
        let store = counting();
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut budget = Budget::load(&store, END_OF_NOVEMBER, start);

        // Small traffic inside the minute: kept in memory.
        budget.record(END_OF_NOVEMBER, 100_000, at(0)).unwrap();
        budget.record(END_OF_NOVEMBER + 1, 100_000, at(1)).unwrap();
        assert_eq!(store.writes.get(), 0);

        // 60 s after the last save the pending bytes are written ...
        budget.record(END_OF_NOVEMBER + 30, 1, at(60)).unwrap();
        assert_eq!(store.writes.get(), 1);
        // ... a megabyte of fresh traffic only waits for the 15 s minimum.
        budget.record(END_OF_NOVEMBER + 31, SAVE_BYTES, at(61)).unwrap();
        assert_eq!(store.writes.get(), 1);
        budget.record(END_OF_NOVEMBER + 45, 0, at(75)).unwrap();
        assert_eq!(store.writes.get(), 2);
        assert_eq!(budget.month_bytes(), 200_001 + SAVE_BYTES);

        // The counter survives a restart in the same month.
        let reloaded = Budget::load(&store, END_OF_NOVEMBER + 40, start);
        assert_eq!(reloaded.month_bytes(), 200_001 + SAVE_BYTES);

        // The first second of December starts from zero, and that is written at once.
        budget.record(DECEMBER, 5, at(80)).unwrap();
        assert_eq!((budget.month_bytes(), budget.today_bytes()), (5, 5));
        assert_eq!(store.writes.get(), 3);

        // A refused write is not retried every tick: the next attempt waits for the intervals again.
        *store.inner.fail_writes.lock().unwrap() = true;
        assert!(budget.record(DECEMBER + 1, SAVE_BYTES, at(100)).is_err());
        assert_eq!(store.writes.get(), 4);
        budget.record(DECEMBER + 2, 1, at(101)).unwrap();
        budget.record(DECEMBER + 3, 1, at(114)).unwrap();
        assert_eq!(store.writes.get(), 4);
        assert!(budget.record(DECEMBER + 15, 1, at(115)).is_err());
        assert_eq!(store.writes.get(), 5);
        *store.inner.fail_writes.lock().unwrap() = false;

        // A restart in the same month and day keeps the totals; after the month changed they read as zero.
        assert_eq!(Budget::load(&store, DECEMBER + 10, start).month_bytes(), 5);
        assert_eq!(Budget::load(&store, 1_798_761_600 + 2 * 86_400, start).month_bytes(), 0);
    }

    #[test]
    fn a_busy_hour_costs_at_most_240_writes_and_an_idle_node_writes_nothing() {
        // About 5 Mbit/s for an hour, inside one UTC day.
        let store = counting();
        let start = Instant::now();
        let first = DECEMBER + 3 * 86_400 + 3_600;
        let mut budget = Budget::load(&store, first, start);

        for second in 1..=3_600 {
            budget
                .record(first + second, 600_000, start + Duration::from_secs(second))
                .unwrap();
        }

        let busy = store.writes.get();

        assert!((200..=240).contains(&busy), "{busy} writes in an hour");

        // Idle: nothing is left unsaved after the minute, and then nothing is written at all.
        for second in 3_601..=4_800 {
            budget
                .record(first + second, 0, start + Duration::from_secs(second))
                .unwrap();
        }

        assert!(store.writes.get() <= busy + 1);

        let idle = store.writes.get();

        for second in 4_801..=6_000 {
            budget
                .record(first + second, 0, start + Duration::from_secs(second))
                .unwrap();
        }

        assert_eq!(store.writes.get(), idle);
    }
}
