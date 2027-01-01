//! Turning one app's raw metric rows into per-instance series.
//!
//! Both `relish metrics` and the dashboard's charts start from the rows the
//! per-app endpoint returns, `(timestamp, name, labels, value)`, and need
//! the same few steps: group by instance, add up the series an instance
//! reports under one name (one per status code, say), turn counters into
//! per-second rates, divide one rate by another for a mean latency, and
//! estimate a histogram's percentiles from its buckets.
//! Keeping that arithmetic here, away from HTTP and rendering, keeps it
//! testable.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::rollup::MetricsQueryRow;

/// A sample: unix seconds and a value.
pub type Point = (u64, f64);

/// Label that names an instance in scraped and process metrics.
pub const INSTANCE_LABEL: &str = "instance";

/// Label naming the node that scraped or collected a sample.
pub const NODE_LABEL: &str = "node";

/// The derived name `relish metrics` lists for an instance's CPU
/// throttling: the percent of its CFS periods that ran out of quota,
/// `100 x rate(process_cpu_throttled_periods_total) /
/// rate(process_cpu_periods_total)`. Never stored; computed when asked.
pub const CPU_THROTTLED_PERCENT: &str = "process_cpu_throttled_percent";

/// Counters and histograms that belong to the runtime, the client library or
/// the node rather than the app's own work, so they never stand in for
/// "requests" or "latency". The ingress's are here because an app query asks
/// only the nodes that run the app, and another node's ingress may have
/// served it.
pub const RUNTIME_METRIC_PREFIXES: [&str; 4] = ["go_", "process_", "promhttp_", "ingress_"];

/// The latency histogram the Prometheus client libraries' HTTP middleware
/// exports, preferred over any other.
pub const PREFERRED_LATENCY_HISTOGRAM: &str = "http_request_duration_seconds";

/// The histogram base name that best reads as latency among `bases`:
/// [`PREFERRED_LATENCY_HISTOGRAM`] if present, else the first of the
/// app's own whose name says duration or latency.
pub fn pick_latency_histogram<'a>(bases: impl Iterator<Item = &'a str> + Clone) -> Option<&'a str> {
    let own = |base: &&str| {
        !RUNTIME_METRIC_PREFIXES
            .iter()
            .any(|prefix| base.starts_with(prefix))
    };
    bases
        .clone()
        .filter(own)
        .find(|base| *base == PREFERRED_LATENCY_HISTOGRAM)
        .or_else(|| {
            bases
                .filter(own)
                .find(|base| base.contains("duration") || base.contains("latency"))
        })
}

/// The histogram that best reads as latency among an app's metric
/// `names` ([`pick_latency_histogram`]), by its base name; its `_sum` and
/// `_count` must both exist.
pub fn latency_histogram(names: &[String]) -> Option<&str> {
    let histograms = names.iter().filter_map(|name| {
        let base = name.strip_suffix("_count")?;
        names
            .iter()
            .any(|other| other.strip_suffix("_sum") == Some(base))
            .then_some(base)
    });
    pick_latency_histogram(histograms)
}

/// One instance's view of one metric.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceSeries {
    /// Instance id, or `-` for samples with no instance label.
    pub instance: String,
    /// Node that reported it, when the samples say.
    pub node: Option<String>,
    /// How many distinct label sets were added together.
    pub series_count: usize,
    /// Values summed across those label sets, oldest first.
    pub points: Vec<Point>,
}

/// Whether `name` holds a counter, judged by Prometheus naming.
///
/// `_total` and `_bucket` are always counters. `_sum` and `_count` are when
/// their sibling exists too, as a histogram or summary exposes both; alone
/// they could be anything (`queue_count` is usually a gauge).
pub fn is_counter(name: &str, all_names: &BTreeSet<&str>) -> bool {
    if name.ends_with("_total") || name.ends_with("_bucket") {
        return true;
    }
    if let Some(base) = name.strip_suffix("_sum") {
        return all_names.contains(format!("{base}_count").as_str());
    }
    if let Some(base) = name.strip_suffix("_count") {
        return all_names.contains(format!("{base}_sum").as_str());
    }
    false
}

/// Group rows by instance and node, adding up samples that share a
/// timestamp.
///
/// Every sample from one scrape of one instance carries the same timestamp,
/// so the sum at a timestamp is that instance's total at that moment. The
/// node is part of the key because instance ids are only unique per node:
/// three frontend replicas on three nodes are each `default__frontend-0`.
/// Instances come back sorted by id, then node.
pub fn per_instance(rows: &[MetricsQueryRow]) -> Vec<InstanceSeries> {
    struct Accumulator {
        label_sets: BTreeSet<String>,
        sums: BTreeMap<u64, f64>,
    }
    let mut by_instance: BTreeMap<(String, Option<String>), Accumulator> = BTreeMap::new();
    for row in rows {
        let labels: BTreeMap<String, String> =
            serde_json::from_str(&row.labels).unwrap_or_default();
        let instance = labels
            .get(INSTANCE_LABEL)
            .cloned()
            .unwrap_or_else(|| "-".to_string());
        let node = labels.get(NODE_LABEL).cloned();
        let entry = by_instance
            .entry((instance, node))
            .or_insert_with(|| Accumulator {
                label_sets: BTreeSet::new(),
                sums: BTreeMap::new(),
            });
        entry.label_sets.insert(row.labels.clone());
        *entry.sums.entry(row.timestamp).or_insert(0.0) += row.value;
    }
    by_instance
        .into_iter()
        .map(|((instance, node), accumulator)| InstanceSeries {
            instance,
            node,
            series_count: accumulator.label_sets.len(),
            points: accumulator.sums.into_iter().collect(),
        })
        .collect()
}

impl InstanceSeries {
    /// What identifies this instance across the cluster: its id and node.
    pub fn key(&self) -> (String, Option<String>) {
        (self.instance.clone(), self.node.clone())
    }

    /// A chart legend entry: the instance id, and the node when known.
    pub fn label(&self) -> String {
        match &self.node {
            Some(node) => format!("{} on {node}", self.instance),
            None => self.instance.clone(),
        }
    }
}

/// Per-second rate between consecutive points of a counter.
///
/// A value lower than the one before is a restart (counters only reset,
/// they never go down), so the rate for that step counts from zero, as
/// Prometheus's `rate()` does. Steps with no elapsed time are skipped.
pub fn rates(points: &[Point]) -> Vec<Point> {
    points
        .windows(2)
        .filter_map(|pair| {
            let [(before_at, before), (at, value)] = [pair[0], pair[1]];
            let elapsed = at.checked_sub(before_at).filter(|elapsed| *elapsed > 0)?;
            let increase = if value >= before {
                value - before
            } else {
                value
            };
            Some((at, increase / elapsed as f64))
        })
        .collect()
}

/// `numerator / denominator` at every timestamp both have, skipping zero
/// denominators. Mean latency is `ratio(rates(sum), rates(count))`.
pub fn ratio(numerator: &[Point], denominator: &[Point]) -> Vec<Point> {
    let denominators: BTreeMap<u64, f64> = denominator.iter().copied().collect();
    numerator
        .iter()
        .filter_map(|(at, value)| {
            let divisor = *denominators.get(at)?;
            (divisor != 0.0).then(|| (*at, value / divisor))
        })
        .collect()
}

/// Series lined up on one shared time axis, the shape a chart library
/// draws: `values[i]` belongs to `timestamps[i]`, `None` where a series
/// has no sample at that time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChartData {
    /// Every timestamp any series has, ascending.
    pub timestamps: Vec<u64>,
    /// One entry per line on the chart.
    pub series: Vec<ChartSeries>,
}

/// One line on a chart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChartSeries {
    /// Legend label, usually the instance id.
    pub label: String,
    /// Values aligned with [`ChartData::timestamps`].
    pub values: Vec<Option<f64>>,
}

/// Line labelled series up on the union of their timestamps.
pub fn align(series: Vec<(String, Vec<Point>)>) -> ChartData {
    let timestamps: Vec<u64> = series
        .iter()
        .flat_map(|(_, points)| points.iter().map(|(at, _)| *at))
        .collect::<BTreeSet<u64>>()
        .into_iter()
        .collect();
    let series = series
        .into_iter()
        .map(|(label, points)| {
            let by_time: BTreeMap<u64, f64> = points.into_iter().collect();
            ChartSeries {
                label,
                values: timestamps
                    .iter()
                    .map(|at| by_time.get(at).copied())
                    .collect(),
            }
        })
        .collect();
    ChartData { timestamps, series }
}

/// How a chart turns one app's rows into lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChartKind {
    /// Values as they are (CPU, memory, queue depth).
    Gauge,
    /// A counter's per-second rate.
    Rate,
    /// A histogram's mean observation, from its `_sum` and `_count`.
    Mean,
    /// One counter's rate as a percent of another's (throttled CFS
    /// periods of all periods).
    Percent,
    /// A histogram's quantile (p99, say), estimated from its `_bucket`
    /// counters over each scrape interval.
    Quantile,
}

/// One line per instance for a gauge or a counter's rate.
///
/// [`ChartKind::Mean`] and [`ChartKind::Percent`] charts need two metrics,
/// and [`ChartKind::Quantile`] a quantile; see [`mean_chart`],
/// [`percent_chart`] and [`quantile_chart`]. Given one here, they draw the
/// values unchanged.
pub fn instance_chart(kind: ChartKind, rows: &[MetricsQueryRow]) -> ChartData {
    align(
        per_instance(rows)
            .into_iter()
            .map(|instance| {
                let label = instance.label();
                let points = match kind {
                    ChartKind::Rate => rates(&instance.points),
                    ChartKind::Gauge
                    | ChartKind::Mean
                    | ChartKind::Percent
                    | ChartKind::Quantile => instance.points,
                };
                (label, points)
            })
            .collect(),
    )
}

/// One line per instance of a histogram's mean observation:
/// `rate(_sum) / rate(_count)` over each scrape interval.
pub fn mean_chart(sum_rows: &[MetricsQueryRow], count_rows: &[MetricsQueryRow]) -> ChartData {
    let sums: BTreeMap<(String, Option<String>), Vec<Point>> = per_instance(sum_rows)
        .into_iter()
        .map(|instance| (instance.key(), rates(&instance.points)))
        .collect();
    align(
        per_instance(count_rows)
            .into_iter()
            .map(|count| {
                let means = sums
                    .get(&count.key())
                    .map(|sum_rates| ratio(sum_rates, &rates(&count.points)))
                    .unwrap_or_default();
                (count.label(), means)
            })
            .collect(),
    )
}

/// Per-instance rates of `numerator` as a percent of `denominator`'s,
/// matched by instance and node. CPU throttling is
/// `percent_rates(throttled periods, periods)`: the share of CFS periods
/// that ran out of quota in each interval. An interval with no periods has
/// no point.
pub fn percent_rates(numerator: &InstanceSeries, denominator: &InstanceSeries) -> Vec<Point> {
    ratio(&rates(&numerator.points), &rates(&denominator.points))
        .into_iter()
        .map(|(at, share)| (at, share * 100.0))
        .collect()
}

/// One line per instance of `100 x rate(numerator) / rate(denominator)`.
pub fn percent_chart(
    numerator_rows: &[MetricsQueryRow],
    denominator_rows: &[MetricsQueryRow],
) -> ChartData {
    let numerators: BTreeMap<(String, Option<String>), InstanceSeries> =
        per_instance(numerator_rows)
            .into_iter()
            .map(|instance| (instance.key(), instance))
            .collect();
    align(
        per_instance(denominator_rows)
            .into_iter()
            .map(|denominator| {
                let points = numerators
                    .get(&denominator.key())
                    .map(|numerator| percent_rates(numerator, &denominator))
                    .unwrap_or_default();
                (denominator.label(), points)
            })
            .collect(),
    )
}

/// Label holding a histogram bucket's upper bound.
pub const BUCKET_BOUND_LABEL: &str = "le";

/// The quantiles `relish metrics` shows for a histogram unless asked for
/// others: the median and the tail.
pub const DEFAULT_QUANTILES: [f64; 3] = [0.5, 0.95, 0.99];

/// One histogram bucket: how many observations were at or below
/// `upper_bound`. Prometheus buckets are cumulative, so the `+Inf` bucket
/// holds every observation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bucket {
    /// The bucket's `le` label as a number; `+Inf` is [`f64::INFINITY`].
    pub upper_bound: f64,
    /// Observations at or below the bound.
    pub count: f64,
}

/// One estimated quantile of a histogram.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Quantile {
    /// Which quantile, from 0 to 1 (0.99 is p99).
    pub q: f64,
    /// The estimate, in the histogram's unit; `None` when the window
    /// observed nothing or the buckets can't answer (no `+Inf` bucket).
    pub value: Option<f64>,
}

/// The `q`-quantile of cumulative `buckets`, interpolated the way
/// Prometheus's `histogram_quantile` does
/// (<https://prometheus.io/docs/prometheus/latest/querying/functions/#histogram_quantile>,
/// `BucketQuantile` in
/// <https://github.com/prometheus/prometheus/blob/main/promql/quantile.go>).
///
/// Find the first bucket whose count reaches `q` times the total, then
/// assume its observations spread evenly between the bound below it (0 for
/// the first bucket) and its own. A rank in the `+Inf` bucket answers the
/// highest finite bound, since nothing more is known; a first bucket whose
/// bound is at or below zero answers that bound. Counts that dip from one
/// bucket to the next (scraped a moment apart) are raised to stay
/// monotonic, as Prometheus does.
///
/// `None` when `q` is outside 0 to 1, when there's no `+Inf` bucket or no
/// finite one, or when the buckets hold no observations: an empty window
/// has no percentiles. Where Prometheus answers NaN or ±Inf, this answers
/// `None`.
pub fn histogram_quantile(q: f64, buckets: &[Bucket]) -> Option<f64> {
    if !(0.0..=1.0).contains(&q) {
        return None;
    }
    let mut buckets = buckets.to_vec();
    buckets.sort_by(|left, right| left.upper_bound.total_cmp(&right.upper_bound));
    let (inf, finite) = buckets.split_last_mut()?;
    if inf.upper_bound != f64::INFINITY || finite.is_empty() {
        return None;
    }
    let mut highest = 0.0_f64;
    for bucket in finite.iter_mut() {
        highest = highest.max(bucket.count);
        bucket.count = highest;
    }
    let observations = inf.count.max(highest);
    if observations <= 0.0 {
        return None;
    }
    let rank = q * observations;
    let Some(index) = finite.iter().position(|bucket| bucket.count >= rank) else {
        return finite.last().map(|bucket| bucket.upper_bound);
    };
    let bucket = finite[index];
    if index == 0 && bucket.upper_bound <= 0.0 {
        return Some(bucket.upper_bound);
    }
    let (start, below) = match index.checked_sub(1) {
        Some(previous) => (finite[previous].upper_bound, finite[previous].count),
        None => (0.0, 0.0),
    };
    let in_bucket = bucket.count - below;
    // Only q = 0 over an empty first bucket lands here; Prometheus answers
    // NaN, and the bucket's lower edge is the honest bound.
    if in_bucket <= 0.0 {
        return Some(start);
    }
    Some(start + (bucket.upper_bound - start) * ((rank - below) / in_bucket))
}

/// Each of `qs` estimated from `buckets`, in order.
pub fn quantiles(qs: &[f64], buckets: &[Bucket]) -> Vec<Quantile> {
    qs.iter()
        .map(|q| Quantile {
            q: *q,
            value: histogram_quantile(*q, buckets),
        })
        .collect()
}

/// A quantile as a column name: 0.99 is `p99`, 0.999 is `p99.9`.
pub fn quantile_label(q: f64) -> String {
    let percent = format!("{:.3}", q * 100.0);
    let percent = percent.trim_end_matches('0').trim_end_matches('.');
    format!("p{percent}")
}

/// A bucket's `le` label as a number, `+Inf` included.
pub fn parse_bound(le: &str) -> Option<f64> {
    match le {
        "+Inf" | "Inf" | "inf" | "+inf" => Some(f64::INFINITY),
        _ => le.parse::<f64>().ok().filter(|bound| bound.is_finite()),
    }
}

/// Add bucket sets together, bound by bound: one instance's label sets, or
/// several instances into an app-wide histogram (`sum by (le)`). Sorted by
/// bound.
pub fn merge_buckets(sets: impl IntoIterator<Item = Vec<Bucket>>) -> Vec<Bucket> {
    let mut merged: Vec<Bucket> = Vec::new();
    for bucket in sets.into_iter().flatten() {
        match merged
            .iter_mut()
            .find(|existing| existing.upper_bound == bucket.upper_bound)
        {
            Some(existing) => existing.count += bucket.count,
            None => merged.push(bucket),
        }
    }
    merged.sort_by(|left, right| left.upper_bound.total_cmp(&right.upper_bound));
    merged
}

/// How much a counter grew over each step between consecutive points. A
/// value lower than the one before is a restart, so that step counts from
/// zero, as in [`rates`]. Steps with no elapsed time are skipped.
fn increases(points: &[Point]) -> Vec<Point> {
    points
        .windows(2)
        .filter_map(|pair| {
            let [(before_at, before), (at, value)] = [pair[0], pair[1]];
            (at > before_at).then_some((
                at,
                if value >= before {
                    value - before
                } else {
                    value
                },
            ))
        })
        .collect()
}

/// One instance's histogram over a window: how much each bucket grew in
/// each scrape interval, with every label set but `le` added together.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceHistogram {
    /// Instance id, or `-` for samples with no instance label.
    pub instance: String,
    /// Node that reported it, when the samples say.
    pub node: Option<String>,
    /// Bucket increases per interval, keyed by the interval's end.
    pub steps: BTreeMap<u64, Vec<Bucket>>,
}

impl InstanceHistogram {
    /// What identifies this instance across the cluster: its id and node.
    pub fn key(&self) -> (String, Option<String>) {
        (self.instance.clone(), self.node.clone())
    }

    /// Buckets over the whole window: every interval added together, like
    /// `increase(x_bucket[window])` without Prometheus's extrapolation to
    /// the window's edges.
    pub fn window(&self) -> Vec<Bucket> {
        merge_buckets(self.steps.values().cloned())
    }

    /// Buckets over the newest interval only, empty without one.
    pub fn latest(&self) -> Vec<Bucket> {
        self.steps
            .last_key_value()
            .map(|(_, buckets)| buckets.clone())
            .unwrap_or_default()
    }
}

/// Group `_bucket` rows by instance and node, and turn each label set's
/// cumulative counts into per-interval increases.
///
/// The increase is taken per label set before adding them up, so one
/// label set restarting (its counts falling to near zero) doesn't wipe out
/// what the others grew by. Rows whose `le` isn't a number are skipped.
/// Instances come back sorted by id, then node.
pub fn bucket_increases(rows: &[MetricsQueryRow]) -> Vec<InstanceHistogram> {
    type InstanceKey = (String, Option<String>);
    let mut label_sets: BTreeMap<&str, (InstanceKey, f64, Vec<Point>)> = BTreeMap::new();
    for row in rows {
        if !label_sets.contains_key(row.labels.as_str()) {
            let labels: BTreeMap<String, String> =
                serde_json::from_str(&row.labels).unwrap_or_default();
            let Some(bound) = labels
                .get(BUCKET_BOUND_LABEL)
                .and_then(|le| parse_bound(le))
            else {
                continue;
            };
            let instance = labels
                .get(INSTANCE_LABEL)
                .cloned()
                .unwrap_or_else(|| "-".to_string());
            let node = labels.get(NODE_LABEL).cloned();
            label_sets.insert(&row.labels, ((instance, node), bound, Vec::new()));
        }
        if let Some((_, _, points)) = label_sets.get_mut(row.labels.as_str()) {
            points.push((row.timestamp, row.value));
        }
    }

    let mut by_instance: BTreeMap<InstanceKey, BTreeMap<u64, Vec<Bucket>>> = BTreeMap::new();
    for (key, upper_bound, mut points) in label_sets.into_values() {
        points.sort_by_key(|(at, _)| *at);
        let steps = by_instance.entry(key).or_default();
        for (at, count) in increases(&points) {
            steps
                .entry(at)
                .or_default()
                .push(Bucket { upper_bound, count });
        }
    }
    by_instance
        .into_iter()
        .map(|((instance, node), steps)| InstanceHistogram {
            instance,
            node,
            steps: steps
                .into_iter()
                .map(|(at, buckets)| (at, merge_buckets([buckets])))
                .collect(),
        })
        .collect()
}

/// One line per instance of a histogram's `q`-quantile over each scrape
/// interval, from its `_bucket` rows. An interval that observed nothing
/// has no point.
pub fn quantile_chart(q: f64, bucket_rows: &[MetricsQueryRow]) -> ChartData {
    align(
        bucket_increases(bucket_rows)
            .into_iter()
            .map(|histogram| {
                let points = histogram
                    .steps
                    .iter()
                    .filter_map(|(at, buckets)| Some((*at, histogram_quantile(q, buckets)?)))
                    .collect();
                let label = match &histogram.node {
                    Some(node) => format!("{} on {node}", histogram.instance),
                    None => histogram.instance.clone(),
                };
                (label, points)
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ingress's histogram sorts before the app's own, and an app query
    /// sees only part of it, so it's never picked.
    #[test]
    fn the_ingress_histogram_never_stands_in_for_the_apps_own_latency() {
        let ingress = "ingress_app_request_duration_seconds";
        let own = "request_duration_seconds";
        assert_eq!(
            pick_latency_histogram([ingress, own].into_iter()),
            Some(own)
        );
        assert_eq!(pick_latency_histogram([ingress].into_iter()), None);
    }

    fn buckets(pairs: &[(f64, f64)]) -> Vec<Bucket> {
        pairs
            .iter()
            .map(|(upper_bound, count)| Bucket {
                upper_bound: *upper_bound,
                count: *count,
            })
            .collect()
    }

    const INF: f64 = f64::INFINITY;

    /// #2848: the interpolation Prometheus's `histogram_quantile` does,
    /// checked against values worked out by hand.
    #[test]
    fn a_quantile_interpolates_linearly_inside_its_bucket() {
        // 100 observations: 50 at or below 0.1, 90 at or below 0.5, all
        // 100 at or below 1.
        let set = buckets(&[(0.1, 50.0), (0.5, 90.0), (1.0, 100.0), (INF, 100.0)]);
        // Rank 50 is the top of the first bucket.
        assert_eq!(histogram_quantile(0.5, &set), Some(0.1));
        // Rank 25 is halfway through the first bucket, which starts at 0.
        assert_eq!(histogram_quantile(0.25, &set), Some(0.05));
        // Rank 70 is halfway through (0.1, 0.5].
        assert!((histogram_quantile(0.7, &set).unwrap() - 0.3).abs() < 1e-12);
        // Rank 95 is halfway through (0.5, 1].
        assert!((histogram_quantile(0.95, &set).unwrap() - 0.75).abs() < 1e-12);
        assert_eq!(histogram_quantile(1.0, &set), Some(1.0));
    }

    #[test]
    fn a_quantile_in_the_inf_bucket_is_the_highest_finite_bound() {
        // 20 of 100 observations are above the last finite bound, so p99
        // can only say "more than 1".
        let set = buckets(&[(0.5, 60.0), (1.0, 80.0), (INF, 100.0)]);
        assert_eq!(histogram_quantile(0.99, &set), Some(1.0));
        assert_eq!(histogram_quantile(0.8, &set), Some(1.0));
    }

    #[test]
    fn a_first_bucket_at_or_below_zero_answers_its_own_bound() {
        let set = buckets(&[(-1.0, 10.0), (0.0, 20.0), (1.0, 30.0), (INF, 30.0)]);
        assert_eq!(histogram_quantile(0.1, &set), Some(-1.0));
        // Above the first bucket, interpolation runs as usual.
        assert!((histogram_quantile(0.5, &set).unwrap() + 0.5).abs() < 1e-12);
    }

    #[test]
    fn buckets_arrive_in_any_order_and_are_sorted_by_bound() {
        let set = buckets(&[(INF, 100.0), (0.5, 90.0), (0.1, 50.0), (1.0, 100.0)]);
        assert_eq!(histogram_quantile(0.5, &set), Some(0.1));
    }

    #[test]
    fn a_quantile_needs_observations_an_inf_bucket_and_a_valid_q() {
        // An empty window: nothing was observed.
        let empty = buckets(&[(0.1, 0.0), (1.0, 0.0), (INF, 0.0)]);
        assert_eq!(histogram_quantile(0.99, &empty), None);
        // No `+Inf` bucket: the total isn't known.
        let no_inf = buckets(&[(0.1, 5.0), (1.0, 10.0)]);
        assert_eq!(histogram_quantile(0.5, &no_inf), None);
        // `+Inf` alone has no finite bound to report.
        assert_eq!(histogram_quantile(0.5, &buckets(&[(INF, 10.0)])), None);
        assert_eq!(histogram_quantile(0.5, &[]), None);
        let set = buckets(&[(0.1, 5.0), (INF, 10.0)]);
        assert_eq!(histogram_quantile(-0.1, &set), None);
        assert_eq!(histogram_quantile(1.5, &set), None);
        assert_eq!(histogram_quantile(f64::NAN, &set), None);
    }

    #[test]
    fn counts_that_dip_between_buckets_are_made_monotonic() {
        // Buckets scraped a moment apart can disagree by a few; a lower
        // bucket never holds more than a higher one.
        let set = buckets(&[(0.1, 50.0), (0.5, 48.0), (1.0, 100.0), (INF, 100.0)]);
        assert_eq!(histogram_quantile(0.5, &set), Some(0.1));
        assert!((histogram_quantile(0.75, &set).unwrap() - 0.75).abs() < 1e-12);
    }

    #[test]
    fn q_zero_with_an_empty_first_bucket_is_its_lower_edge() {
        let set = buckets(&[(0.1, 0.0), (1.0, 10.0), (INF, 10.0)]);
        assert_eq!(histogram_quantile(0.0, &set), Some(0.0));
    }

    fn bucket_row(timestamp: u64, instance: &str, le: &str, value: f64) -> MetricsQueryRow {
        row(
            timestamp,
            "lat_bucket",
            &format!(r#"{{"instance":"{instance}","node":"n1","le":"{le}"}}"#),
            value,
        )
    }

    #[test]
    fn bucket_increases_add_label_sets_and_count_resets_from_zero() {
        let rows = vec![
            // Two paths, one bucket set each.
            row(
                10,
                "lat_bucket",
                r#"{"instance":"a","le":"0.1","path":"/"}"#,
                10.0,
            ),
            row(
                10,
                "lat_bucket",
                r#"{"instance":"a","le":"+Inf","path":"/"}"#,
                20.0,
            ),
            row(
                10,
                "lat_bucket",
                r#"{"instance":"a","le":"0.1","path":"/x"}"#,
                100.0,
            ),
            row(
                10,
                "lat_bucket",
                r#"{"instance":"a","le":"+Inf","path":"/x"}"#,
                100.0,
            ),
            row(
                20,
                "lat_bucket",
                r#"{"instance":"a","le":"0.1","path":"/"}"#,
                15.0,
            ),
            row(
                20,
                "lat_bucket",
                r#"{"instance":"a","le":"+Inf","path":"/"}"#,
                30.0,
            ),
            // `/x` restarted: 100 → 4 means 4 since the restart.
            row(
                20,
                "lat_bucket",
                r#"{"instance":"a","le":"0.1","path":"/x"}"#,
                4.0,
            ),
            row(
                20,
                "lat_bucket",
                r#"{"instance":"a","le":"+Inf","path":"/x"}"#,
                4.0,
            ),
        ];
        let histograms = bucket_increases(&rows);
        assert_eq!(histograms.len(), 1);
        assert_eq!(histograms[0].instance, "a");
        assert_eq!(histograms[0].window(), buckets(&[(0.1, 9.0), (INF, 14.0)]));
    }

    #[test]
    fn the_window_adds_every_step_and_latest_is_the_newest() {
        let rows = vec![
            bucket_row(10, "a", "0.1", 0.0),
            bucket_row(10, "a", "+Inf", 0.0),
            bucket_row(20, "a", "0.1", 10.0),
            bucket_row(20, "a", "+Inf", 10.0),
            bucket_row(30, "a", "0.1", 10.0),
            bucket_row(30, "a", "+Inf", 20.0),
        ];
        let histogram = &bucket_increases(&rows)[0];
        assert_eq!(histogram.window(), buckets(&[(0.1, 10.0), (INF, 20.0)]));
        assert_eq!(histogram.latest(), buckets(&[(0.1, 0.0), (INF, 10.0)]));
        // One sample per bucket has no interval yet.
        let one = bucket_increases(&rows[..2]);
        assert_eq!(one[0].window(), Vec::new());
    }

    #[test]
    fn rows_without_a_bound_are_not_buckets() {
        let rows = vec![
            row(10, "lat_bucket", r#"{"instance":"a"}"#, 1.0),
            row(10, "lat_bucket", r#"{"instance":"a","le":"x"}"#, 1.0),
        ];
        assert!(bucket_increases(&rows).is_empty());
    }

    #[test]
    fn buckets_from_several_instances_merge_by_bound() {
        let merged = merge_buckets([
            buckets(&[(0.1, 1.0), (INF, 2.0)]),
            buckets(&[(INF, 5.0), (0.1, 3.0), (0.5, 4.0)]),
        ]);
        assert_eq!(merged, buckets(&[(0.1, 4.0), (0.5, 4.0), (INF, 7.0)]));
    }

    #[test]
    fn a_quantile_chart_draws_one_line_per_instance_per_interval() {
        let mut rows = Vec::new();
        for (at, low, all) in [(10, 0.0, 0.0), (20, 90.0, 100.0), (30, 90.0, 100.0)] {
            rows.push(bucket_row(at, "a", "0.1", low));
            rows.push(bucket_row(at, "a", "1", all));
            rows.push(bucket_row(at, "a", "+Inf", all));
        }
        let chart = quantile_chart(0.5, &rows);
        // Nothing was observed between 20 and 30, so that step has no point.
        assert_eq!(chart.timestamps, vec![20]);
        assert_eq!(chart.series[0].label, "a on n1");
        let p50 = chart.series[0].values[0].unwrap();
        assert!((p50 - 0.1 * 50.0 / 90.0).abs() < 1e-12, "{p50}");
    }

    #[test]
    fn quantile_labels_read_as_percentiles() {
        assert_eq!(quantile_label(0.5), "p50");
        assert_eq!(quantile_label(0.95), "p95");
        assert_eq!(quantile_label(0.999), "p99.9");
        assert_eq!(quantile_label(1.0), "p100");
    }

    #[test]
    fn a_rate_chart_draws_one_rate_line_per_instance() {
        let rows = vec![
            row(10, "req_total", r#"{"instance":"a"}"#, 0.0),
            row(20, "req_total", r#"{"instance":"a"}"#, 100.0),
            row(12, "req_total", r#"{"instance":"b"}"#, 0.0),
            row(22, "req_total", r#"{"instance":"b"}"#, 20.0),
        ];
        let chart = instance_chart(ChartKind::Rate, &rows);
        assert_eq!(chart.timestamps, vec![20, 22]);
        assert_eq!(chart.series[0].label, "a");
        assert_eq!(chart.series[0].values, vec![Some(10.0), None]);
        assert_eq!(chart.series[1].values, vec![None, Some(2.0)]);
    }

    #[test]
    fn a_mean_chart_divides_sum_rate_by_count_rate() {
        let sum = vec![
            row(10, "lat_sum", r#"{"instance":"a"}"#, 0.0),
            row(20, "lat_sum", r#"{"instance":"a"}"#, 2.0),
        ];
        let count = vec![
            row(10, "lat_count", r#"{"instance":"a"}"#, 0.0),
            row(20, "lat_count", r#"{"instance":"a"}"#, 40.0),
        ];
        let chart = mean_chart(&sum, &count);
        assert_eq!(chart.timestamps, vec![20]);
        assert_eq!(chart.series[0].values, vec![Some(0.05)]);
    }

    /// #2847: CPU throttling as a percent of CFS periods, per instance.
    #[test]
    fn a_percent_chart_divides_one_rate_by_another() {
        let throttled = vec![
            row(10, "t_total", r#"{"instance":"a"}"#, 0.0),
            row(20, "t_total", r#"{"instance":"a"}"#, 25.0),
            row(30, "t_total", r#"{"instance":"a"}"#, 25.0),
        ];
        let periods = vec![
            row(10, "p_total", r#"{"instance":"a"}"#, 0.0),
            row(20, "p_total", r#"{"instance":"a"}"#, 100.0),
            row(30, "p_total", r#"{"instance":"a"}"#, 100.0),
        ];
        let chart = percent_chart(&throttled, &periods);
        // No periods ran in the second interval, so it has no point.
        assert_eq!(chart.timestamps, vec![20]);
        assert_eq!(chart.series[0].values, vec![Some(25.0)]);
    }

    fn row(timestamp: u64, name: &str, labels: &str, value: f64) -> MetricsQueryRow {
        MetricsQueryRow {
            timestamp,
            metric_name: name.to_string(),
            labels: labels.to_string(),
            value,
        }
    }

    #[test]
    fn counters_are_recognised_by_name_and_by_sibling() {
        let names: BTreeSet<&str> = [
            "http_requests_total",
            "latency_seconds_bucket",
            "latency_seconds_sum",
            "latency_seconds_count",
            "queue_count",
            "go_goroutines",
        ]
        .into_iter()
        .collect();
        assert!(is_counter("http_requests_total", &names));
        assert!(is_counter("latency_seconds_bucket", &names));
        assert!(is_counter("latency_seconds_sum", &names));
        assert!(is_counter("latency_seconds_count", &names));
        assert!(!is_counter("queue_count", &names));
        assert!(!is_counter("go_goroutines", &names));
    }

    #[test]
    fn per_instance_sums_label_sets_at_each_timestamp() {
        let rows = vec![
            row(
                10,
                "req",
                r#"{"instance":"a","node":"n1","status":"200"}"#,
                5.0,
            ),
            row(
                10,
                "req",
                r#"{"instance":"a","node":"n1","status":"500"}"#,
                1.0,
            ),
            row(
                20,
                "req",
                r#"{"instance":"a","node":"n1","status":"200"}"#,
                8.0,
            ),
            row(
                20,
                "req",
                r#"{"instance":"a","node":"n1","status":"500"}"#,
                2.0,
            ),
            row(
                12,
                "req",
                r#"{"instance":"b","node":"n2","status":"200"}"#,
                3.0,
            ),
        ];
        let series = per_instance(&rows);
        assert_eq!(
            series,
            vec![
                InstanceSeries {
                    instance: "a".to_string(),
                    node: Some("n1".to_string()),
                    series_count: 2,
                    points: vec![(10, 6.0), (20, 10.0)],
                },
                InstanceSeries {
                    instance: "b".to_string(),
                    node: Some("n2".to_string()),
                    series_count: 1,
                    points: vec![(12, 3.0)],
                },
            ]
        );
    }

    /// Z6.7: each node numbers its own replicas, so three frontends on three
    /// nodes are all `default__frontend-0`. Grouping by id alone merged them
    /// into one instance whose points jumped between replicas.
    #[test]
    fn replicas_with_the_same_id_on_different_nodes_stay_apart() {
        let rows = vec![
            row(10, "req_total", r#"{"instance":"f-0","node":"n1"}"#, 100.0),
            row(20, "req_total", r#"{"instance":"f-0","node":"n1"}"#, 150.0),
            row(11, "req_total", r#"{"instance":"f-0","node":"n2"}"#, 7.0),
            row(21, "req_total", r#"{"instance":"f-0","node":"n2"}"#, 17.0),
        ];
        let series = per_instance(&rows);
        assert_eq!(series.len(), 2);
        assert_eq!(series[0].node.as_deref(), Some("n1"));
        assert_eq!(series[0].points, vec![(10, 100.0), (20, 150.0)]);
        assert_eq!(series[1].node.as_deref(), Some("n2"));
        assert_eq!(series[1].points, vec![(11, 7.0), (21, 17.0)]);

        let chart = instance_chart(ChartKind::Rate, &rows);
        let labels: Vec<&str> = chart.series.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["f-0 on n1", "f-0 on n2"]);
        assert_eq!(chart.series[0].values, vec![Some(5.0), None]);
        assert_eq!(chart.series[1].values, vec![None, Some(1.0)]);
    }

    #[test]
    fn a_mean_chart_pairs_sum_and_count_by_instance_and_node() {
        let sum = vec![
            row(10, "lat_sum", r#"{"instance":"f-0","node":"n1"}"#, 0.0),
            row(20, "lat_sum", r#"{"instance":"f-0","node":"n1"}"#, 1.0),
            row(10, "lat_sum", r#"{"instance":"f-0","node":"n2"}"#, 0.0),
            row(20, "lat_sum", r#"{"instance":"f-0","node":"n2"}"#, 30.0),
        ];
        let count = vec![
            row(10, "lat_count", r#"{"instance":"f-0","node":"n1"}"#, 0.0),
            row(20, "lat_count", r#"{"instance":"f-0","node":"n1"}"#, 100.0),
            row(10, "lat_count", r#"{"instance":"f-0","node":"n2"}"#, 0.0),
            row(20, "lat_count", r#"{"instance":"f-0","node":"n2"}"#, 100.0),
        ];
        let chart = mean_chart(&sum, &count);
        assert_eq!(chart.series[0].values, vec![Some(0.01)]);
        assert_eq!(chart.series[1].values, vec![Some(0.3)]);
    }

    #[test]
    fn samples_without_an_instance_group_under_a_dash() {
        let series = per_instance(&[row(1, "m", r#"{"app":"x"}"#, 1.0)]);
        assert_eq!(series[0].instance, "-");
        assert_eq!(series[0].node, None);
    }

    #[test]
    fn rates_divide_increase_by_elapsed_seconds() {
        assert_eq!(
            rates(&[(0, 0.0), (10, 50.0), (20, 150.0)]),
            vec![(10, 5.0), (20, 10.0)]
        );
    }

    #[test]
    fn a_counter_reset_counts_from_zero() {
        // 100 → 30 means the process restarted and has served 30 since.
        assert_eq!(rates(&[(0, 100.0), (10, 30.0)]), vec![(10, 3.0)]);
    }

    #[test]
    fn rates_skip_repeated_timestamps_and_need_two_points() {
        assert_eq!(rates(&[(5, 1.0), (5, 2.0)]), vec![]);
        assert_eq!(rates(&[(5, 1.0)]), vec![]);
        assert_eq!(rates(&[]), vec![]);
    }

    #[test]
    fn ratio_is_mean_latency_from_sum_and_count_rates() {
        let sum_rate = vec![(10, 0.5), (20, 0.0), (30, 1.0)];
        let count_rate = vec![(10, 10.0), (20, 0.0), (30, 4.0)];
        assert_eq!(ratio(&sum_rate, &count_rate), vec![(10, 0.05), (30, 0.25)]);
    }

    #[test]
    fn align_fills_missing_points_with_none() {
        let data = align(vec![
            ("a".to_string(), vec![(10, 1.0), (20, 2.0)]),
            ("b".to_string(), vec![(15, 5.0)]),
        ]);
        assert_eq!(data.timestamps, vec![10, 15, 20]);
        assert_eq!(data.series[0].values, vec![Some(1.0), None, Some(2.0)]);
        assert_eq!(data.series[1].values, vec![None, Some(5.0), None]);
    }
}
