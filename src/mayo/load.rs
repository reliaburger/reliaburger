//! Latency against load (#2849): an app's latency histogram cut into
//! whole minutes, and those minutes grouped by how busy they were.
//!
//! "Slow at peak" is a question about two series at once: at what request
//! rate does p99 take off? A latency histogram answers both halves by
//! itself. Its `+Inf` bucket counts every request it timed, so a minute's
//! bucket increases give that minute's request rate and its percentiles
//! from the same observations. Nothing else has to be lined up with it,
//! and the rate is exactly the traffic the latency describes.
//!
//! [`load_bands`] sorts the minutes into rate bands of equal width, from
//! the quietest minute to the busiest, and estimates each band's
//! percentiles from its minutes' buckets added together. `relish metrics
//! APP --by-load` prints them, and `relish wtf` judges the busiest band
//! against the quieter half of the minutes for a knee.

use std::collections::BTreeMap;

use serde::Serialize;

use super::series::{self, Bucket, InstanceHistogram, Quantile};

/// Rate bands `relish metrics --by-load` shows: enough to see where the
/// curve bends, few enough that each band holds a few minutes of a
/// fifteen-minute window.
pub const LOAD_BANDS: usize = 5;

/// Seconds in a minute, the unit every load reading is counted in.
pub const MINUTE_SECONDS: u64 = 60;

/// The quantiles a load band shows unless asked for others: the median
/// and the tail.
pub const LOAD_QUANTILES: [f64; 2] = [0.5, 0.99];

/// One minute of an app's latency histogram: how much each bucket grew in
/// the samples taken that minute, every instance added together.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadMinute {
    /// Unix timestamp, in seconds, the minute starts at: a whole multiple
    /// of 60, so minutes from several nodes line up.
    pub minute: u64,
    /// The minute's bucket increases, sorted by bound.
    pub buckets: Vec<Bucket>,
}

impl LoadMinute {
    /// Requests the histogram timed in this minute: its `+Inf` bucket.
    pub fn requests(&self) -> f64 {
        observations(&self.buckets)
    }

    /// Requests per second over the minute.
    pub fn requests_per_second(&self) -> f64 {
        self.requests() / MINUTE_SECONDS as f64
    }
}

/// How many observations a set of cumulative buckets holds: the largest
/// count, which is the `+Inf` bucket's when the counts are consistent.
pub fn observations(buckets: &[Bucket]) -> f64 {
    buckets
        .iter()
        .map(|bucket| bucket.count)
        .fold(0.0, f64::max)
}

/// One instance's histogram as whole minutes: each scrape interval's
/// increase lands in the minute the interval ended in.
pub fn instance_minutes(histogram: &InstanceHistogram) -> Vec<LoadMinute> {
    merge_minutes(histogram.steps.iter().map(|(at, buckets)| LoadMinute {
        minute: at - at % MINUTE_SECONDS,
        buckets: buckets.clone(),
    }))
}

/// Add minutes that start at the same time together, bucket by bucket:
/// several instances into one app, or several scrapes into one minute.
/// Sorted by minute.
pub fn merge_minutes(minutes: impl IntoIterator<Item = LoadMinute>) -> Vec<LoadMinute> {
    let mut by_minute: BTreeMap<u64, Vec<Vec<Bucket>>> = BTreeMap::new();
    for minute in minutes {
        by_minute
            .entry(minute.minute)
            .or_default()
            .push(minute.buckets);
    }
    by_minute
        .into_iter()
        .map(|(minute, sets)| LoadMinute {
            minute,
            buckets: series::merge_buckets(sets),
        })
        .collect()
}

/// The minutes that lie wholly inside `start..end`. The minute the window
/// opens in and the one still in progress hold only part of a minute's
/// requests, and would read as a dip in load that never happened.
pub fn whole_minutes(minutes: Vec<LoadMinute>, start: u64, end: u64) -> Vec<LoadMinute> {
    minutes
        .into_iter()
        .filter(|minute| minute.minute >= start && minute.minute + MINUTE_SECONDS <= end)
        .collect()
}

/// The minutes that saw requests, grouped into `count` rate bands of
/// equal width from the quietest minute's rate to the busiest's, lowest
/// band first. Every band is there, empty or not. When every minute ran at
/// the same rate there's one band: load didn't move. No minutes with
/// requests, or `count` of zero, is no bands.
pub fn band_members(minutes: &[LoadMinute], count: usize) -> Vec<Vec<&LoadMinute>> {
    let busy: Vec<&LoadMinute> = minutes
        .iter()
        .filter(|minute| minute.requests() > 0.0)
        .collect();
    let Some((low, high)) = rate_range(&busy) else {
        return Vec::new();
    };
    if count == 0 {
        return Vec::new();
    }
    let count = if high > low { count } else { 1 };
    let width = (high - low) / count as f64;
    let mut bands: Vec<Vec<&LoadMinute>> = vec![Vec::new(); count];
    for minute in busy {
        let index = if width > 0.0 {
            // The busiest minute sits on the top edge; it belongs to the
            // top band, not one past it.
            (((minute.requests_per_second() - low) / width) as usize).min(count - 1)
        } else {
            0
        };
        bands[index].push(minute);
    }
    bands
}

/// The quietest and busiest rates, in requests per second.
fn rate_range(minutes: &[&LoadMinute]) -> Option<(f64, f64)> {
    let rates = minutes.iter().map(|minute| minute.requests_per_second());
    let low = rates.clone().reduce(f64::min)?;
    let high = rates.reduce(f64::max)?;
    Some((low, high))
}

/// One rate band of [`load_bands`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoadBand {
    /// The band's lowest rate, in requests per second.
    pub low: f64,
    /// The band's highest rate, in requests per second. The busiest
    /// minute is in the top band, so its `high` is that minute's rate.
    pub high: f64,
    /// Whole minutes whose rate fell in the band.
    pub minutes: usize,
    /// Requests the histogram timed in those minutes.
    pub requests: f64,
    /// Percentiles of every request in those minutes, from their buckets
    /// added together; each `None` when the band has no minutes.
    pub quantiles: Vec<Quantile>,
}

/// `minutes` grouped into `count` rate bands ([`band_members`]), with
/// each band's `qs` (0 to 1) estimated from its minutes' buckets added
/// together, Prometheus's `histogram_quantile` over `sum by (le)`.
pub fn load_bands(minutes: &[LoadMinute], count: usize, qs: &[f64]) -> Vec<LoadBand> {
    let members = band_members(minutes, count);
    let busy: Vec<&LoadMinute> = members.iter().flatten().copied().collect();
    let Some((low, high)) = rate_range(&busy) else {
        return Vec::new();
    };
    let width = (high - low) / members.len() as f64;
    members
        .iter()
        .enumerate()
        .map(|(index, band)| {
            let buckets = merged(band);
            LoadBand {
                low: low + width * index as f64,
                high: if index + 1 == members.len() {
                    high
                } else {
                    low + width * (index + 1) as f64
                },
                minutes: band.len(),
                requests: observations(&buckets),
                quantiles: series::quantiles(qs, &buckets),
            }
        })
        .collect()
}

/// The buckets of several minutes added together.
pub fn merged(minutes: &[&LoadMinute]) -> Vec<Bucket> {
    series::merge_buckets(minutes.iter().map(|minute| minute.buckets.clone()))
}

/// An instance's request rate, in requests per second, and its buckets
/// over its newest scrape intervals, for `relish top` (#2849): every
/// interval but the first, whose start [`InstanceHistogram`] doesn't keep.
/// `None` with fewer than two intervals, too few to time.
pub fn recent_rate(histogram: &InstanceHistogram) -> Option<(f64, Vec<Bucket>)> {
    let first = *histogram.steps.keys().next()?;
    let last = *histogram.steps.keys().next_back()?;
    if last <= first {
        return None;
    }
    let buckets = series::merge_buckets(
        histogram
            .steps
            .range(first + 1..)
            .map(|(_, buckets)| buckets.clone()),
    );
    Some((observations(&buckets) / (last - first) as f64, buckets))
}

/// The mean of several minutes' request rates; zero for none.
pub fn mean_rate(minutes: &[&LoadMinute]) -> f64 {
    if minutes.is_empty() {
        return 0.0;
    }
    minutes
        .iter()
        .map(|minute| minute.requests_per_second())
        .sum::<f64>()
        / minutes.len() as f64
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Bucket bounds of the Prometheus client libraries' default
    /// histogram, in seconds.
    const BOUNDS: [f64; 11] = [
        0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
    ];

    /// A minute that served `rate` requests a second, every one taking
    /// `latency` seconds.
    pub(crate) fn minute_at(minute: u64, rate: f64, latency: f64) -> LoadMinute {
        let requests = rate * MINUTE_SECONDS as f64;
        let mut buckets: Vec<Bucket> = BOUNDS
            .iter()
            .map(|bound| Bucket {
                upper_bound: *bound,
                count: if latency <= *bound { requests } else { 0.0 },
            })
            .collect();
        buckets.push(Bucket {
            upper_bound: f64::INFINITY,
            count: requests,
        });
        LoadMinute {
            minute: minute * MINUTE_SECONDS,
            buckets,
        }
    }

    /// #2849: `relish top`'s rate is the requests after the first
    /// interval over the time they took; one interval can't be timed.
    #[test]
    fn the_recent_rate_counts_every_interval_after_the_first() {
        let step = |count| {
            vec![
                Bucket {
                    upper_bound: 0.1,
                    count,
                },
                Bucket {
                    upper_bound: f64::INFINITY,
                    count,
                },
            ]
        };
        let mut histogram = InstanceHistogram {
            instance: "web-0".to_string(),
            node: None,
            steps: BTreeMap::from([(10, step(999.0)), (20, step(50.0)), (30, step(70.0))]),
        };
        let (rate, buckets) = recent_rate(&histogram).expect("a rate");
        assert_eq!(rate, 6.0);
        assert_eq!(observations(&buckets), 120.0);
        histogram.steps.retain(|at, _| *at == 10);
        assert_eq!(recent_rate(&histogram), None);
    }

    #[test]
    fn a_minutes_rate_is_its_inf_bucket_over_sixty_seconds() {
        let minute = minute_at(0, 12.5, 0.02);
        assert_eq!(minute.requests(), 750.0);
        assert_eq!(minute.requests_per_second(), 12.5);
    }

    #[test]
    fn scrape_intervals_land_in_the_minute_they_end_in() {
        let bucket = |count| {
            vec![
                Bucket {
                    upper_bound: 0.1,
                    count,
                },
                Bucket {
                    upper_bound: f64::INFINITY,
                    count,
                },
            ]
        };
        let histogram = InstanceHistogram {
            instance: "web-0".to_string(),
            node: None,
            steps: BTreeMap::from([(130, bucket(10.0)), (160, bucket(20.0)), (180, bucket(5.0))]),
        };
        let minutes = instance_minutes(&histogram);
        assert_eq!(
            minutes
                .iter()
                .map(|minute| (minute.minute, minute.requests()))
                .collect::<Vec<_>>(),
            vec![(120, 30.0), (180, 5.0)]
        );
    }

    #[test]
    fn instances_add_up_minute_by_minute() {
        let merged = merge_minutes([
            minute_at(1, 10.0, 0.02),
            minute_at(2, 10.0, 0.02),
            minute_at(1, 5.0, 0.2),
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].requests_per_second(), 15.0);
        assert_eq!(merged[1].requests_per_second(), 10.0);
    }

    #[test]
    fn the_window_keeps_only_whole_minutes() {
        let minutes: Vec<LoadMinute> = (0..5).map(|m| minute_at(m, 1.0, 0.02)).collect();
        // The window opens at 30 s into minute 0 and closes 10 s into
        // minute 4: minutes 1 to 3 are whole.
        let kept = whole_minutes(minutes, 30, 250);
        assert_eq!(
            kept.iter().map(|minute| minute.minute).collect::<Vec<_>>(),
            vec![60, 120, 180]
        );
    }

    #[test]
    fn minutes_sort_into_equal_width_rate_bands() {
        let minutes: Vec<LoadMinute> = [10.0, 12.0, 30.0, 50.0, 50.0, 0.0]
            .iter()
            .enumerate()
            .map(|(index, rate)| minute_at(index as u64, *rate, 0.02))
            .collect();
        let bands = band_members(&minutes, 4);
        // 10 to 50 in four bands of 10 req/s; a minute with no requests
        // has no latency and belongs to no band.
        let rates: Vec<Vec<f64>> = bands
            .iter()
            .map(|band| band.iter().map(|m| m.requests_per_second()).collect())
            .collect();
        assert_eq!(
            rates,
            vec![vec![10.0, 12.0], vec![], vec![30.0], vec![50.0, 50.0]]
        );
    }

    #[test]
    fn a_steady_load_is_one_band() {
        let minutes: Vec<LoadMinute> = (0..4).map(|m| minute_at(m, 20.0, 0.02)).collect();
        assert_eq!(band_members(&minutes, LOAD_BANDS).len(), 1);
        assert!(band_members(&[], LOAD_BANDS).is_empty());
        assert!(band_members(&minutes, 0).is_empty());
    }

    #[test]
    fn each_band_has_its_own_percentiles_and_edges() {
        let minutes = vec![
            minute_at(0, 10.0, 0.02),
            minute_at(1, 10.0, 0.02),
            minute_at(2, 50.0, 0.8),
        ];
        let bands = load_bands(&minutes, 2, &[0.99]);
        assert_eq!(bands.len(), 2);
        assert_eq!((bands[0].low, bands[0].high), (10.0, 30.0));
        assert_eq!((bands[1].low, bands[1].high), (30.0, 50.0));
        assert_eq!(bands[0].minutes, 2);
        assert_eq!(bands[0].requests, 1200.0);
        let p99 = |band: &LoadBand| band.quantiles[0].value.unwrap();
        assert!(p99(&bands[0]) < 0.025, "{bands:?}");
        assert!(p99(&bands[1]) > 0.5, "{bands:?}");
    }

    #[test]
    fn an_empty_band_has_no_percentiles() {
        let minutes = vec![minute_at(0, 10.0, 0.02), minute_at(1, 50.0, 0.02)];
        let bands = load_bands(&minutes, 3, &[0.5]);
        assert_eq!(bands[1].minutes, 0);
        assert_eq!(bands[1].quantiles[0].value, None);
    }
}
