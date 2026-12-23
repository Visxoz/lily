//! A Jam's time: this PC's milliseconds, the relay's against them, and rate limits.

use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

/// Offset before the relay's time is known.
pub const UNKNOWN: i64 = i64::MIN;
const MINUTE: i64 = 60_000;

static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Milliseconds since the first call, counting any the PC slept through.
pub fn ticks() -> i64 {
    i64::try_from(ORIGIN.elapsed().as_millis()).unwrap_or(i64::MAX)
}

/// When `ticks` reads `at`.
pub fn instant(at: i64) -> Instant {
    *ORIGIN + Duration::from_millis(at.unsigned_abs())
}

pub fn relay_time(offset: &AtomicI64, now: i64) -> Option<i64> {
    let offset = offset.load(Ordering::Relaxed);
    (offset != UNKNOWN).then(|| now.saturating_add(offset).max(0))
}

/// The relay's clock, estimated from its quickest answer.
pub struct Clock {
    /// Shared with the handle, which reads it without waiting.
    offset: Arc<AtomicI64>,
    best: i64,
}

impl Clock {
    pub fn new(offset: Arc<AtomicI64>) -> Self {
        Self {
            offset,
            best: i64::MAX,
        }
    }

    /// Measures afresh, from `seed` if the relay just gave its time.
    pub fn reset(&mut self, seed: Option<i64>, now: i64) {
        self.best = i64::MAX;
        if let Some(seed) = seed {
            self.offset.store(seed - now, Ordering::Relaxed);
        }
    }

    pub fn sample(&mut self, sent: i64, received: i64, relay: i64) {
        let trip = received - sent;
        if (0..=1_000).contains(&trip) && trip < self.best {
            self.best = trip;
            self.offset
                .store(relay - (sent + trip / 2), Ordering::Relaxed);
        }
    }

    pub fn relay_time(&self, now: i64) -> Option<i64> {
        relay_time(&self.offset, now)
    }
}

/// Lets `burst` through at once, then one every `every_ms`.
pub struct Bucket {
    capacity: i64,
    interval: i64,
    credit: i64,
    last: i64,
}

impl Bucket {
    pub fn new(burst: i64, every_ms: i64) -> Self {
        let capacity = burst * every_ms;
        Self {
            capacity,
            interval: every_ms,
            credit: capacity,
            last: 0,
        }
    }

    pub fn take(&mut self, now: i64) -> bool {
        if now < self.last {
            return false;
        }
        self.credit = self
            .credit
            .saturating_add(now - self.last)
            .min(self.capacity);
        self.last = now;
        if self.credit < self.interval {
            return false;
        }
        self.credit -= self.interval;
        true
    }
}

/// At most `limit` in any minute, so a burst can't straddle two windows.
pub struct Minute {
    limit: usize,
    times: Vec<i64>,
    oldest: usize,
}

impl Minute {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            times: Vec::new(),
            oldest: 0,
        }
    }

    /// When the next will be let through.
    pub fn next_ms(&self) -> i64 {
        if self.times.len() < self.limit {
            return 0;
        }
        self.times[self.oldest].saturating_add(MINUTE)
    }

    pub fn accept(&mut self, now: i64) -> bool {
        if now < self.next_ms() {
            return false;
        }
        if self.times.len() < self.limit {
            self.times.push(now);
        } else {
            self.times[self.oldest] = now;
            self.oldest = (self.oldest + 1) % self.limit;
        }
        true
    }

    /// Counts the latest from `now`, for a slow lookup whose song starts only then.
    pub fn postpone_latest(&mut self, now: i64) {
        let latest = self.oldest.checked_sub(1);
        let latest = latest.or(self.times.len().checked_sub(1));
        if let Some(time) = latest.and_then(|at| self.times.get_mut(at)) {
            *time = now.max(*time);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quickest_answer_sets_the_relays_time() {
        let mut clock = Clock::new(Arc::new(AtomicI64::new(UNKNOWN)));
        clock.sample(0, 1_001, 2_100);
        assert_eq!(clock.relay_time(1_001), None, "too slow to trust");
        clock.sample(1_000, 1_200, 2_000);
        clock.sample(1_200, 1_250, 2_225);
        clock.sample(1_400, 1_600, 2_700);
        assert_eq!(clock.relay_time(1_700), Some(2_700));
        clock.reset(Some(i64::MAX), 3);
        assert_eq!(clock.relay_time(10), Some(i64::MAX));
        clock.reset(Some(0), 50);
        assert_eq!(clock.relay_time(10), Some(0));
    }

    #[test]
    fn a_bucket_refills_at_its_rate_and_never_overfills() {
        let mut bucket = Bucket::new(2, 1_000);
        assert!(bucket.take(5_000));
        assert!(bucket.take(5_000));
        assert!(!bucket.take(5_999));
        assert!(bucket.take(6_000));
        assert!(!bucket.take(4_000), "time never runs back");
        let later = i64::MAX;
        assert!(bucket.take(later) && bucket.take(later) && !bucket.take(later));
    }

    #[test]
    fn a_minute_rolls_and_can_count_from_a_later_start() {
        let mut minute = Minute::new(2);
        minute.postpone_latest(9);
        assert_eq!(minute.next_ms(), 0);
        assert!(minute.accept(0) && minute.accept(30_000));
        assert!(!minute.accept(59_999));
        assert!(minute.accept(60_000));
        assert_eq!(minute.next_ms(), 90_000);
        assert!(minute.accept(90_000));
        minute.postpone_latest(100_000);
        assert_eq!(minute.next_ms(), 120_000);
        assert!(minute.accept(120_000));
        assert_eq!(minute.next_ms(), 160_000);
    }
}
