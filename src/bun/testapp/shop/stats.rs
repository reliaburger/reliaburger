//! Latency histograms, counters and gauges for the shop's three modes.
//!
//! Each latency is recorded twice, by one `observe` call:
//!
//! - into Prometheus buckets, cumulative since start, for `/metrics`;
//! - into a fine window histogram that the 10-second summary line (and
//!   loadgen's one-second record) empties each time it reads it.
//!
//! The fine histogram keeps two significant digits of microseconds: values
//! under 100 µs exactly, then 100, 110, …, 990 µs, then 1.0, 1.1, … ms, and
//! so on up to 100 seconds. A bucket is at most 10% wide, so a p99 read from
//! it is within 10% of the true value. That's what lets the runner recompute
//! a window's p99 from loadgen's log and compare it with an agent's number
//! (the design's "numbers honest" check allows 15%).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Upper bounds (seconds) of the Prometheus histograms' buckets.
///
/// Wider than the plain test app's: the knee turns tens of milliseconds into
/// seconds, and a histogram that stops at one second would hide it.
pub const PROMETHEUS_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Number of fine buckets: 100 exact ones under 100 µs, then six decades
/// (100 µs to 100 s) of 90 buckets each.
const FINE_BUCKETS: usize = 100 + 6 * 90;

/// The fine bucket a latency of `micros` falls in. Anything past 100 s lands
/// in the last bucket.
pub fn fine_index(micros: u64) -> usize {
    if micros < 100 {
        return micros as usize;
    }
    // `step` is the bucket width: 10 for 100..1000, 100 for 1000..10000, …
    let mut step = 10u64;
    let mut decade = 0usize;
    while micros >= step * 100 && decade < 5 {
        step *= 10;
        decade += 1;
    }
    let mantissa = (micros / step).min(99) as usize;
    100 + decade * 90 + (mantissa - 10)
}

/// The lower bound, in microseconds, of fine bucket `index`.
pub fn fine_lower_bound(index: usize) -> u64 {
    if index < 100 {
        return index as u64;
    }
    let decade = (index - 100) / 90;
    let mantissa = ((index - 100) % 90 + 10) as u64;
    mantissa * 10u64.pow(decade as u32 + 1)
}

/// The width, in microseconds, of fine bucket `index`.
fn fine_width(index: usize) -> u64 {
    if index < 100 {
        return 1;
    }
    10u64.pow(((index - 100) / 90) as u32 + 1)
}

/// What one window of a [`LatencyHistogram`] held, by fine bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    counts: Vec<u64>,
}

impl Window {
    /// An empty window.
    pub fn empty() -> Self {
        Self {
            counts: vec![0; FINE_BUCKETS],
        }
    }

    /// How many latencies the window holds.
    pub fn count(&self) -> u64 {
        self.counts.iter().sum()
    }

    /// Add another window's counts to this one.
    pub fn merge(&mut self, other: &Window) {
        for (mine, theirs) in self.counts.iter_mut().zip(&other.counts) {
            *mine += theirs;
        }
    }

    /// The `q` quantile (0.0 to 1.0), as the middle of the bucket it falls
    /// in, or `None` for an empty window.
    pub fn quantile(&self, q: f64) -> Option<Duration> {
        let total = self.count();
        if total == 0 {
            return None;
        }
        // The rank of the q-th observation, counting from 1: p99 of 100
        // values is the 99th, of 1000 the 990th.
        let rank = ((q * total as f64).ceil() as u64).clamp(1, total);
        let mut seen = 0;
        for (index, count) in self.counts.iter().enumerate() {
            seen += count;
            if seen >= rank {
                let middle = fine_lower_bound(index) as f64 + fine_width(index) as f64 / 2.0;
                return Some(Duration::from_secs_f64(middle / 1_000_000.0));
            }
        }
        None
    }

    /// The non-empty buckets as `LOWER_US:COUNT` pairs joined by commas, as
    /// loadgen's one-second record writes them. Self-describing: a bucket's
    /// lower bound has two significant digits, and its width is one unit of
    /// the second one.
    pub fn encode(&self) -> String {
        self.counts
            .iter()
            .enumerate()
            .filter(|(_, count)| **count > 0)
            .map(|(index, count)| format!("{}:{count}", fine_lower_bound(index)))
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// A latency histogram: Prometheus buckets since start, and a fine window
/// for quantiles that [`LatencyHistogram::take_window`] empties.
///
/// Atomics, not a lock: every request task records into the same
/// histogram, and a relaxed increment is all a counter needs. A window
/// taken while a request records may count that request in this window or
/// the next; the summaries don't need better.
#[derive(Debug)]
pub struct LatencyHistogram {
    prometheus: [AtomicU64; PROMETHEUS_BUCKETS.len()],
    count: AtomicU64,
    sum_micros: AtomicU64,
    window: Vec<AtomicU64>,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            prometheus: Default::default(),
            count: AtomicU64::new(0),
            sum_micros: AtomicU64::new(0),
            window: (0..FINE_BUCKETS).map(|_| AtomicU64::new(0)).collect(),
        }
    }
}

impl LatencyHistogram {
    /// Record one latency.
    pub fn observe(&self, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        for (bound, bucket) in PROMETHEUS_BUCKETS.iter().zip(&self.prometheus) {
            if seconds <= *bound {
                bucket.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
        self.window[fine_index(micros)].fetch_add(1, Ordering::Relaxed);
    }

    /// Empty the window and return what it held.
    pub fn take_window(&self) -> Window {
        Window {
            counts: self
                .window
                .iter()
                .map(|bucket| bucket.swap(0, Ordering::Relaxed))
                .collect(),
        }
    }

    /// The Prometheus text for this histogram under `name`.
    pub fn render(&self, name: &str, help: &str) -> String {
        let count = self.count.load(Ordering::Relaxed);
        let mut body = format!("# HELP {name} {help}\n# TYPE {name} histogram\n");
        for (bound, bucket) in PROMETHEUS_BUCKETS.iter().zip(&self.prometheus) {
            body.push_str(&format!(
                "{name}_bucket{{le=\"{bound}\"}} {}\n",
                bucket.load(Ordering::Relaxed)
            ));
        }
        body.push_str(&format!("{name}_bucket{{le=\"+Inf\"}} {count}\n"));
        let sum = self.sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        body.push_str(&format!("{name}_sum {sum}\n{name}_count {count}\n"));
        body
    }
}

/// A gauge that also remembers its highest value since the last summary,
/// so "pool 5/5 busy" or "active max 10/20" reports the window's peak, not
/// whatever the value happened to be at the tick.
#[derive(Debug, Default)]
pub struct PeakGauge {
    value: AtomicU64,
    peak: AtomicU64,
}

impl PeakGauge {
    /// Raise the gauge by one.
    pub fn increment(&self) {
        let now = self.value.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak.fetch_max(now, Ordering::Relaxed);
    }

    /// Raise the gauge by one if it's below `limit`, and say whether it did.
    /// The check and the raise are one atomic step, so two callers racing
    /// for the last place can't both get it.
    pub fn increment_below(&self, limit: u64) -> bool {
        // A compare-and-swap loop rather than `fetch_update`, which newer
        // compilers deprecate under a name older ones don't have.
        let mut now = self.value.load(Ordering::Relaxed);
        loop {
            if now >= limit {
                return false;
            }
            match self.value.compare_exchange_weak(
                now,
                now + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.peak.fetch_max(now + 1, Ordering::Relaxed);
                    return true;
                }
                Err(actual) => now = actual,
            }
        }
    }

    /// Lower the gauge by one.
    pub fn decrement(&self) {
        self.value.fetch_sub(1, Ordering::Relaxed);
    }

    /// The current value.
    pub fn get(&self) -> u64 {
        self.value.load(Ordering::Relaxed)
    }

    /// The highest value since the last call, and start the next window at
    /// the current value.
    pub fn take_peak(&self) -> u64 {
        let current = self.value.load(Ordering::Relaxed);
        self.peak.swap(current, Ordering::Relaxed).max(current)
    }
}

/// A gauge line in Prometheus text.
pub fn render_gauge(name: &str, help: &str, value: impl std::fmt::Display) -> String {
    format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n")
}

/// A milliseconds figure for a summary line: one decimal under 10 ms, so a
/// fast local run doesn't read "p50 0 ms".
pub fn format_ms(duration: Option<Duration>) -> String {
    match duration {
        None => "-".to_string(),
        Some(duration) => {
            let ms = duration.as_secs_f64() * 1000.0;
            if ms < 10.0 {
                format!("{ms:.1}")
            } else {
                format!("{}", ms.round() as u64)
            }
        }
    }
}

/// An HTTP response carrying Prometheus text.
pub fn metrics_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fine_buckets_keep_two_significant_digits() {
        assert_eq!(fine_index(0), 0);
        assert_eq!(fine_index(99), 99);
        assert_eq!(fine_lower_bound(fine_index(100)), 100);
        assert_eq!(fine_lower_bound(fine_index(109)), 100);
        assert_eq!(fine_lower_bound(fine_index(110)), 110);
        assert_eq!(fine_lower_bound(fine_index(31_456)), 31_000);
        assert_eq!(fine_lower_bound(fine_index(2_140_000)), 2_100_000);
        assert_eq!(fine_lower_bound(fine_index(99_999_999)), 99_000_000);
        // Past 100 s everything shares the last bucket.
        assert_eq!(fine_index(500_000_000), FINE_BUCKETS - 1);
    }

    #[test]
    fn every_bucket_index_round_trips_through_its_lower_bound() {
        for index in 0..FINE_BUCKETS {
            assert_eq!(fine_index(fine_lower_bound(index)), index, "{index}");
        }
    }

    #[test]
    fn quantiles_come_from_the_window_and_taking_it_empties_it() {
        let histogram = LatencyHistogram::default();
        for _ in 0..98 {
            histogram.observe(Duration::from_millis(20));
        }
        histogram.observe(Duration::from_millis(2000));
        histogram.observe(Duration::from_millis(2000));
        let window = histogram.take_window();
        assert_eq!(window.count(), 100);
        let p50 = window.quantile(0.5).unwrap().as_secs_f64();
        let p99 = window.quantile(0.99).unwrap().as_secs_f64();
        assert!((p50 - 0.0205).abs() < 0.001, "{p50}");
        assert!((p99 - 2.05).abs() < 0.06, "{p99}");
        assert_eq!(histogram.take_window().count(), 0);
        assert_eq!(histogram.take_window().quantile(0.99), None);
    }

    #[test]
    fn a_window_encodes_its_non_empty_buckets() {
        let histogram = LatencyHistogram::default();
        histogram.observe(Duration::from_micros(31_400));
        histogram.observe(Duration::from_micros(31_900));
        histogram.observe(Duration::from_micros(2_140_000));
        assert_eq!(
            histogram.take_window().encode(),
            "31000:2,2100000:1".to_string()
        );
    }

    #[test]
    fn prometheus_text_parses_with_the_scraper_and_is_cumulative() {
        let histogram = LatencyHistogram::default();
        histogram.observe(Duration::from_millis(3));
        histogram.observe(Duration::from_millis(2000));
        let body = histogram.render("db_pool_wait_seconds", "Time to get a connection.");
        let parsed = crate::mayo::scrape::parse_prometheus_text(&body);
        let bucket = |le: &str| {
            parsed
                .iter()
                .find(|m| {
                    m.key.name.as_str() == "db_pool_wait_seconds_bucket"
                        && m.key.labels.get("le").map(String::as_str) == Some(le)
                })
                .map(|m| m.value)
        };
        assert_eq!(bucket("0.005"), Some(1.0));
        assert_eq!(bucket("1"), Some(1.0));
        assert_eq!(bucket("2.5"), Some(2.0));
        assert_eq!(bucket("+Inf"), Some(2.0));
    }

    #[test]
    fn a_peak_gauge_reports_the_windows_highest_value() {
        let gauge = PeakGauge::default();
        gauge.increment();
        gauge.increment();
        gauge.increment();
        gauge.decrement();
        gauge.decrement();
        assert_eq!(gauge.get(), 1);
        assert_eq!(gauge.take_peak(), 3);
        // The next window starts from where the gauge is now.
        assert_eq!(gauge.take_peak(), 1);
    }

    #[test]
    fn increment_below_stops_at_the_limit() {
        let gauge = PeakGauge::default();
        assert!(gauge.increment_below(2));
        assert!(gauge.increment_below(2));
        assert!(!gauge.increment_below(2));
        assert_eq!(gauge.get(), 2);
        assert_eq!(gauge.take_peak(), 2);
    }

    #[test]
    fn milliseconds_read_well_at_both_ends() {
        assert_eq!(format_ms(Some(Duration::from_micros(400))), "0.4");
        assert_eq!(format_ms(Some(Duration::from_millis(31))), "31");
        assert_eq!(format_ms(Some(Duration::from_millis(2140))), "2140");
        assert_eq!(format_ms(None), "-");
    }
}
