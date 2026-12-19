//! When Bun writes an in-memory metrics or rollup buffer to Parquet.
//!
//! Every flush is a new Parquet file and at least two fsyncs. On a
//! copy-on-write filesystem such as the appliance's btrfs, each fsync also
//! writes tree-log and metadata blocks, so a small file costs far more on
//! the device than its size. A flush a minute was about 0.55 GB a day per
//! buffer on an idle node (#2587). Flushing every ten minutes, or sooner
//! when the buffer grows large, cuts that tenfold, and queries lose nothing:
//! they read the unflushed buffer as well as the files.

use std::time::{Duration, Instant};

/// How often Bun flushes the metrics buffer to Parquet.
///
/// Ten minutes, not one (#2587): idle-node disk writes drop tenfold, and
/// queries still see every sample from the buffer. The cost is what a crash
/// loses: up to ten minutes of samples instead of one. A graceful shutdown
/// flushes everything.
pub const METRICS_FLUSH_INTERVAL: Duration = Duration::from_secs(600);

/// Buffered metric rows that bring a flush forward.
///
/// At about 200 bytes a row this is about 2 MB of memory, and a busy node
/// reaches it long before the buffer's cap (1,000,000 rows) sheds anything.
/// An idle node buffers about 6,000 rows in ten minutes, so it still
/// flushes on the interval. It was 50,000 in 0.3.5, which cost a 3-node
/// cluster about 50 MiB of Bun memory for no write saving an idle node
/// sees (#2663).
pub const METRICS_FLUSH_ROWS: usize = 10_000;

/// How often Bun flushes the rollup buffer to Parquet. Ten minutes, for the
/// same reasons as [`METRICS_FLUSH_INTERVAL`].
pub const ROLLUP_FLUSH_INTERVAL: Duration = Duration::from_secs(600);

/// Buffered rollup rows that bring a flush forward: well under the rollup
/// buffer's 1,000,000-row cap, so a large cluster flushes before shedding.
/// 10,000, like [`METRICS_FLUSH_ROWS`] (#2663).
pub const ROLLUP_FLUSH_ROWS: usize = 10_000;

/// Decides when a buffer is due a flush: once `interval` has passed since
/// the last attempt, or sooner once it holds `max_rows`.
///
/// After a failed flush only the interval retries, so a full disk doesn't
/// turn every collection tick into another failing write.
#[derive(Debug, Clone)]
pub struct FlushSchedule {
    interval: Duration,
    max_rows: usize,
    last_attempt: Instant,
    failing: bool,
}

impl FlushSchedule {
    /// A schedule whose first interval starts at `now`.
    pub fn new(interval: Duration, max_rows: usize, now: Instant) -> Self {
        Self {
            interval,
            max_rows,
            last_attempt: now,
            failing: false,
        }
    }

    /// Whether a buffer holding `buffered_rows` should be flushed at `now`.
    /// An empty buffer never is.
    pub fn due(&self, now: Instant, buffered_rows: usize) -> bool {
        if buffered_rows == 0 {
            return false;
        }
        let waited = now.saturating_duration_since(self.last_attempt) >= self.interval;
        waited || (!self.failing && buffered_rows >= self.max_rows)
    }

    /// Record a flush attempt at `now` and whether it succeeded.
    pub fn attempted(&mut self, now: Instant, succeeded: bool) {
        self.last_attempt = now;
        self.failing = !succeeded;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn schedule(start: Instant) -> FlushSchedule {
        FlushSchedule::new(10 * MINUTE, 100, start)
    }

    /// #2663: a 50,000-row threshold cost a 3-node cluster about 50 MiB of
    /// Bun memory in 0.3.5. Both buffers flush by 10,000 rows, every profile.
    #[test]
    fn both_buffers_flush_by_ten_thousand_rows() {
        assert_eq!(METRICS_FLUSH_ROWS, 10_000);
        assert_eq!(ROLLUP_FLUSH_ROWS, 10_000);
    }

    #[test]
    fn a_small_buffer_waits_for_the_interval() {
        let start = Instant::now();
        let schedule = schedule(start);
        for minute in 1..10 {
            assert!(
                !schedule.due(start + minute * MINUTE, 99),
                "minute {minute}"
            );
        }
        assert!(schedule.due(start + 10 * MINUTE, 1));
    }

    #[test]
    fn a_buffer_at_the_row_threshold_flushes_early() {
        let start = Instant::now();
        let schedule = schedule(start);
        assert!(schedule.due(start + Duration::from_secs(10), 100));
    }

    #[test]
    fn an_empty_buffer_is_never_due() {
        let start = Instant::now();
        assert!(!schedule(start).due(start + 60 * MINUTE, 0));
    }

    #[test]
    fn the_interval_restarts_at_each_attempt() {
        let start = Instant::now();
        let mut schedule = schedule(start);
        schedule.attempted(start + 10 * MINUTE, true);
        assert!(!schedule.due(start + 19 * MINUTE, 50));
        assert!(schedule.due(start + 20 * MINUTE, 50));
    }

    #[test]
    fn after_a_failed_flush_only_the_interval_retries() {
        let start = Instant::now();
        let mut schedule = schedule(start);
        schedule.attempted(start, false);
        assert!(!schedule.due(start + MINUTE, 1_000));
        assert!(schedule.due(start + 10 * MINUTE, 1_000));
        schedule.attempted(start + 10 * MINUTE, true);
        assert!(schedule.due(start + 11 * MINUTE, 1_000));
    }
}
