//! `relish metrics`: an app's own Prometheus metrics, scraped by the nodes
//! running it, without a Prometheus install.
//!
//! Without `--name` it lists every metric the app exposes with one number
//! each: the latest value summed across instances for a gauge, the
//! per-second rate for a counter, the mean observation and percentiles for
//! a histogram. With `--name` it shows one metric per instance, with a
//! sparkline.
//!
//! Percentiles come from the histogram's `_bucket` counters, interpolated
//! as Prometheus's `histogram_quantile` does ([`series::histogram_quantile`]):
//! p50, p95 and p99 unless `--quantile` names others. Beside them is the
//! rate the histogram observed at, which for a latency histogram is the
//! request rate.
//!
//! With `--by-load` it relates latency to load (#2849): the window's whole
//! minutes grouped by request rate, with p50 and p99 per rate band, so the
//! rate at which the tail takes off is one table, not two series lined up
//! by eye ([`crate::mayo::load`]).
//!
//! Next to what the app exposes, the node's own per-instance series appear:
//! CPU, memory and the CPU throttling counters, plus one derived line,
//! [`series::CPU_THROTTLED_PERCENT`], computed here from two of those
//! counters rather than stored.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Serialize;

use super::client::BunClient;
use super::output::sparkline;
use super::{OutputFormat, RelishError};
use crate::mayo::load::{self, LoadBand};
use crate::mayo::rollup::MetricsQueryRow;
use crate::mayo::series::{self, InstanceSeries, Point, Quantile};

/// Samples fetched per series for the overview: two, so a counter has a rate.
const OVERVIEW_SAMPLES_PER_SERIES: u32 = 2;

/// Most points one sparkline shows (the newest ones).
const SPARKLINE_WIDTH: usize = 30;

/// How a metric's values are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MetricType {
    /// A value that goes up and down; shown as the latest value.
    Gauge,
    /// A value that only grows; shown as a per-second rate.
    Counter,
    /// `_bucket`, `_sum` and `_count` series; shown as the mean observation
    /// and percentiles.
    Histogram,
    /// One counter's rate as a percent of another's, derived at query time
    /// (CPU throttling).
    Ratio,
}

impl MetricType {
    fn as_str(self) -> &'static str {
        match self {
            MetricType::Gauge => "gauge",
            MetricType::Counter => "counter",
            MetricType::Histogram => "histogram",
            MetricType::Ratio => "ratio",
        }
    }
}

/// One line of the overview.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricSummary {
    /// Metric name; a histogram's base name without `_bucket`/`_sum`/`_count`.
    pub name: String,
    /// How [`MetricSummary::value`] was computed.
    pub kind: MetricType,
    /// Distinct label sets across all instances.
    pub series: usize,
    /// Instances reporting it.
    pub instances: usize,
    /// Gauge: latest value summed across instances. Counter: per-second
    /// rate summed across instances. Histogram: mean observation over the
    /// last scrape interval. `None` until there are enough samples.
    pub value: Option<f64>,
    /// Histogram only: percentiles over the last scrape interval, from the
    /// buckets of every instance added together.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quantiles: Vec<Quantile>,
    /// Histogram only: observations per second over the last scrape
    /// interval, added across instances. For a latency histogram that's
    /// the request rate the percentiles were measured at (#2849).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<f64>,
}

/// `--by-load`: an app's latency against its request rate (#2849).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LatencyByLoad {
    /// The histogram read, by its base name.
    pub metric: String,
    /// Whole minutes in the window that the bands were made from.
    pub minutes: usize,
    /// Rate bands, quietest first ([`load::load_bands`]).
    pub bands: Vec<LoadBand>,
}

/// One instance's line in the `--name` view.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InstanceMetric {
    /// Instance id.
    pub instance: String,
    /// Node that scraped it.
    pub node: Option<String>,
    /// Label sets added together for this instance.
    pub series: usize,
    /// Latest value (gauge, counter), or mean observation over the whole
    /// window (histogram).
    pub latest: Option<f64>,
    /// Per-second rate (counter) or observations per second (histogram).
    pub rate: Option<f64>,
    /// What the sparkline draws: values for a gauge, rates for a counter,
    /// means for a histogram. Oldest first.
    pub trend: Vec<Point>,
    /// Histogram only: percentiles over the whole window, from this
    /// instance's buckets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quantiles: Vec<Quantile>,
}

/// `--quantile`'s value: a number from 0 to 1.
pub fn parse_quantile(text: &str) -> Result<f64, String> {
    let q: f64 = text
        .parse()
        .map_err(|_| format!("{text:?} is not a number; try 0.99 for p99"))?;
    if (0.0..=1.0).contains(&q) {
        Ok(q)
    } else {
        Err(format!("{text} is outside 0 to 1; try 0.99 for p99"))
    }
}

/// `relish metrics <app>`: fetch through the entry node and print.
///
/// `quantiles` are the histogram percentiles to show, from 0 to 1; empty
/// means [`series::DEFAULT_QUANTILES`], or [`load::LOAD_QUANTILES`] with
/// `by_load`.
pub async fn metrics(
    app: &str,
    namespace: &str,
    name: Option<&str>,
    since: &str,
    quantiles: &[f64],
    by_load: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let window = super::fault::parse_duration(since)?;
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let start = now.saturating_sub(window.as_secs());
    let client = BunClient::default_local();

    if by_load {
        let quantiles = if quantiles.is_empty() {
            &load::LOAD_QUANTILES[..]
        } else {
            quantiles
        };
        return latency_by_load(
            &client,
            app,
            namespace,
            name,
            since,
            (start, now),
            quantiles,
            output,
        )
        .await;
    }
    let quantiles = if quantiles.is_empty() {
        &series::DEFAULT_QUANTILES[..]
    } else {
        quantiles
    };

    let Some(name) = name else {
        let result = client
            .app_metrics_since(
                app,
                namespace,
                None,
                start,
                Some(OVERVIEW_SAMPLES_PER_SERIES),
            )
            .await?;
        print_warnings(&result.warnings);
        let summaries = summarise(&result.data, quantiles);
        return match output {
            OutputFormat::Human => {
                print!("{}", render_overview(namespace, app, since, &summaries));
                Ok(())
            }
            _ => print_structured(&summaries, output),
        };
    };

    if name == series::CPU_THROTTLED_PERCENT {
        let throttled = client
            .app_metrics_since(
                app,
                namespace,
                Some(crate::mayo::collector::CPU_THROTTLED_PERIODS_METRIC),
                start,
                None,
            )
            .await?;
        let periods = client
            .app_metrics_since(
                app,
                namespace,
                Some(crate::mayo::collector::CPU_PERIODS_METRIC),
                start,
                None,
            )
            .await?;
        print_warnings(&throttled.warnings);
        print_warnings(&periods.warnings);
        let instances = throttled_instances(&throttled.data, &periods.data);
        return match output {
            OutputFormat::Human => {
                print!(
                    "{}",
                    render_detail(namespace, app, name, since, MetricType::Ratio, &instances)
                );
                Ok(())
            }
            _ => print_structured(&instances, output),
        };
    }

    let result = client
        .app_metrics_since(app, namespace, Some(name), start, None)
        .await?;
    print_warnings(&result.warnings);
    let (kind, instances) = if result.data.is_empty() {
        // `--name http_request_duration_seconds` names a histogram by its
        // base; its samples live under `_sum` and `_count`, its
        // percentiles under `_bucket`.
        let sum = client
            .app_metrics_since(app, namespace, Some(&format!("{name}_sum")), start, None)
            .await?;
        let count = client
            .app_metrics_since(app, namespace, Some(&format!("{name}_count")), start, None)
            .await?;
        if sum.data.is_empty() || count.data.is_empty() {
            (counter_or_gauge(name), Vec::new())
        } else {
            // A summary has `_sum` and `_count` but no buckets, so no
            // percentiles; its quantile series are gauges of their own.
            let buckets = client
                .app_metrics_since(app, namespace, Some(&format!("{name}_bucket")), start, None)
                .await?;
            print_warnings(&buckets.warnings);
            (
                MetricType::Histogram,
                histogram_instances(&sum.data, &count.data, &buckets.data, quantiles),
            )
        }
    } else {
        let kind = counter_or_gauge(name);
        (kind, instance_metrics(kind, &result.data))
    };
    match output {
        OutputFormat::Human => {
            print!(
                "{}",
                render_detail(namespace, app, name, since, kind, &instances)
            );
            Ok(())
        }
        _ => print_structured(&instances, output),
    }
}

/// `relish metrics APP --by-load`: find the latency histogram (or take
/// `name`), read its buckets over `window` (start and end, Unix seconds)
/// and print them by rate band.
#[allow(clippy::too_many_arguments)]
async fn latency_by_load(
    client: &BunClient,
    app: &str,
    namespace: &str,
    name: Option<&str>,
    since: &str,
    window: (u64, u64),
    quantiles: &[f64],
    output: OutputFormat,
) -> Result<(), RelishError> {
    let start = window.0;
    let metric = match name {
        Some(name) => Some(name.to_string()),
        None => {
            let overview = client
                .app_metrics_since(
                    app,
                    namespace,
                    None,
                    start,
                    Some(OVERVIEW_SAMPLES_PER_SERIES),
                )
                .await?;
            print_warnings(&overview.warnings);
            let names: Vec<String> = overview
                .data
                .iter()
                .map(|row| row.metric_name.clone())
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect();
            series::latency_histogram(&names).map(str::to_string)
        }
    };
    let Some(metric) = metric else {
        return Err(RelishError::InvalidArgument {
            argument: app.to_string(),
            reason: format!(
                "{namespace}/{app} exports no latency histogram in the last {since} (a \
                 `_bucket`, `_sum` and `_count` whose name says duration or latency); name one \
                 with --name"
            ),
        });
    };
    let buckets = client
        .app_metrics_since(
            app,
            namespace,
            Some(&format!("{metric}_bucket")),
            start,
            None,
        )
        .await?;
    print_warnings(&buckets.warnings);
    let result = by_load(&metric, &buckets.data, window, quantiles);
    match output {
        OutputFormat::Human => {
            print!("{}", render_by_load(namespace, app, since, &result));
            Ok(())
        }
        _ => print_structured(&result, output),
    }
}

/// A histogram's `_bucket` rows over `window` (start and end, Unix
/// seconds) as whole minutes, every instance added together, grouped into
/// [`load::LOAD_BANDS`] rate bands with `quantiles` (0 to 1) for each.
pub fn by_load(
    metric: &str,
    bucket_rows: &[MetricsQueryRow],
    window: (u64, u64),
    quantiles: &[f64],
) -> LatencyByLoad {
    let minutes = load::whole_minutes(
        load::merge_minutes(
            series::bucket_increases(bucket_rows)
                .iter()
                .flat_map(load::instance_minutes),
        ),
        window.0,
        window.1,
    );
    LatencyByLoad {
        metric: metric.to_string(),
        minutes: minutes.len(),
        bands: load::load_bands(&minutes, load::LOAD_BANDS, quantiles),
    }
}

/// The `--by-load` table: one line per rate band, quietest first.
pub fn render_by_load(namespace: &str, app: &str, since: &str, result: &LatencyByLoad) -> String {
    if result.bands.is_empty() {
        return format!(
            "no requests in {} for {namespace}/{app} in the whole minutes of the last {since}\n",
            result.metric
        );
    }
    let mut output = format!(
        "{namespace}/{app} {} by request rate (last {since}, {} whole minutes)\n",
        result.metric, result.minutes
    );
    let rates: Vec<String> = result
        .bands
        .iter()
        .map(|band| format!("{}-{}", format_rate(band.low), format_rate(band.high)))
        .collect();
    let rate_width = rates
        .iter()
        .map(String::len)
        .max()
        .unwrap_or(0)
        .max("REQ/S".len());
    let headers: String = result.bands[0]
        .quantiles
        .iter()
        .map(|quantile| format!("  {:>9}", series::quantile_label(quantile.q).to_uppercase()))
        .collect();
    let _ = writeln!(
        output,
        "{:<rate_width$}  {:>7}  {:>9}{headers}",
        "REQ/S", "MINUTES", "REQUESTS"
    );
    for (band, rate) in result.bands.iter().zip(&rates) {
        let cells: String = band
            .quantiles
            .iter()
            .map(|quantile| {
                let value = quantile.value.map_or_else(
                    || "-".to_string(),
                    |value| format_observation(&result.metric, value),
                );
                format!("  {value:>9}")
            })
            .collect();
        let _ = writeln!(
            output,
            "{rate:<rate_width$}  {:>7}  {:>9}{cells}",
            band.minutes,
            format_number(band.requests)
        );
    }
    output
}

fn print_warnings(warnings: &[crate::mayo::rollup::QueryWarning]) {
    for warning in warnings {
        eprintln!("warning: {warning:?}");
    }
}

fn print_structured<T: Serialize>(value: &T, output: OutputFormat) -> Result<(), RelishError> {
    match output {
        OutputFormat::Yaml => {
            print!(
                "{}",
                yaml_serde::to_string(value).map_err(RelishError::SerialiseYaml)?
            );
        }
        _ => println!(
            "{}",
            serde_json::to_string_pretty(value).map_err(RelishError::SerialiseJson)?
        ),
    }
    Ok(())
}

/// A single metric's type from its name alone, for `--name`: a counter by
/// Prometheus naming (`_total`, or a histogram's `_bucket`/`_sum`/`_count`).
fn counter_or_gauge(name: &str) -> MetricType {
    let counter = ["_total", "_bucket", "_sum", "_count"]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    if counter {
        MetricType::Counter
    } else {
        MetricType::Gauge
    }
}

/// The newest per-second rate of a counter's points.
fn last_rate(points: &[Point]) -> Option<f64> {
    series::rates(points).last().map(|(_, rate)| *rate)
}

fn last_value(points: &[Point]) -> Option<f64> {
    points.last().map(|(_, value)| *value)
}

/// Add up optional per-instance numbers; `None` if no instance has one.
fn sum_present(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    values
        .flatten()
        .fold(None, |total, value| Some(total.unwrap_or(0.0) + value))
}

/// Reduce an app's rows to one summary per metric, sorted by name, with
/// `quantiles` (0 to 1) for each histogram.
pub fn summarise(rows: &[MetricsQueryRow], quantiles: &[f64]) -> Vec<MetricSummary> {
    let mut by_name: BTreeMap<&str, Vec<MetricsQueryRow>> = BTreeMap::new();
    for row in rows {
        by_name
            .entry(row.metric_name.as_str())
            .or_default()
            .push(row.clone());
    }
    let names: BTreeSet<&str> = by_name.keys().copied().collect();
    let histograms: BTreeSet<&str> = names
        .iter()
        .filter_map(|name| name.strip_suffix("_bucket"))
        .filter(|base| {
            names.contains(format!("{base}_sum").as_str())
                && names.contains(format!("{base}_count").as_str())
        })
        .collect();
    let part_of_histogram = |name: &str| {
        ["_bucket", "_sum", "_count"].iter().any(|suffix| {
            name.strip_suffix(suffix)
                .is_some_and(|base| histograms.contains(base))
        })
    };

    let mut summaries = Vec::new();
    for base in &histograms {
        let sum = series::per_instance(&by_name[format!("{base}_sum").as_str()]);
        let count = series::per_instance(&by_name[format!("{base}_count").as_str()]);
        let sum_rate = sum_present(sum.iter().map(|s| last_rate(&s.points)));
        let count_rate = sum_present(count.iter().map(|s| last_rate(&s.points)));
        let mean = match (sum_rate, count_rate) {
            (Some(sum), Some(count)) if count > 0.0 => Some(sum / count),
            _ => None,
        };
        // The app-wide histogram over the newest interval: every
        // instance's buckets added bound by bound, `sum by (le)`.
        let buckets = series::merge_buckets(
            series::bucket_increases(&by_name[format!("{base}_bucket").as_str()])
                .iter()
                .map(series::InstanceHistogram::latest),
        );
        summaries.push(MetricSummary {
            name: base.to_string(),
            kind: MetricType::Histogram,
            series: count.iter().map(|s| s.series_count).sum(),
            instances: count.len(),
            value: mean,
            quantiles: series::quantiles(quantiles, &buckets),
            rate: count_rate,
        });
    }
    for (name, rows) in &by_name {
        if part_of_histogram(name) {
            continue;
        }
        let instances = series::per_instance(rows);
        let kind = if series::is_counter(name, &names) {
            MetricType::Counter
        } else {
            MetricType::Gauge
        };
        let value = match kind {
            MetricType::Counter => sum_present(instances.iter().map(|s| last_rate(&s.points))),
            _ => sum_present(instances.iter().map(|s| last_value(&s.points))),
        };
        summaries.push(MetricSummary {
            name: name.to_string(),
            kind,
            series: instances.iter().map(|s| s.series_count).sum(),
            instances: instances.len(),
            value,
            quantiles: Vec::new(),
            rate: None,
        });
    }
    if let Some(throttled) = throttled_summary(&by_name) {
        summaries.push(throttled);
    }
    summaries.sort_by(|left, right| left.name.cmp(&right.name));
    summaries
}

/// The derived [`series::CPU_THROTTLED_PERCENT`] line: the app's throttled
/// CFS periods as a percent of all its periods over the newest interval,
/// added up across instances, or `None` without both counters.
fn throttled_summary(by_name: &BTreeMap<&str, Vec<MetricsQueryRow>>) -> Option<MetricSummary> {
    use crate::mayo::collector::{CPU_PERIODS_METRIC, CPU_THROTTLED_PERIODS_METRIC};
    let periods = series::per_instance(by_name.get(CPU_PERIODS_METRIC)?);
    let throttled = series::per_instance(by_name.get(CPU_THROTTLED_PERIODS_METRIC)?);
    let period_rate = sum_present(periods.iter().map(|s| last_rate(&s.points)));
    let throttled_rate = sum_present(throttled.iter().map(|s| last_rate(&s.points)));
    // No periods in the interval means nothing was throttled.
    let value = throttled_rate.zip(period_rate).map(|(throttled, periods)| {
        if periods > 0.0 {
            throttled / periods * 100.0
        } else {
            0.0
        }
    });
    Some(MetricSummary {
        name: series::CPU_THROTTLED_PERCENT.to_string(),
        kind: MetricType::Ratio,
        series: periods.iter().map(|s| s.series_count).sum(),
        instances: periods.len(),
        value,
        quantiles: Vec::new(),
        rate: None,
    })
}

/// Per-instance lines for the throttled percent, from the throttled-period
/// and period counters' rows.
pub fn throttled_instances(
    throttled_rows: &[MetricsQueryRow],
    period_rows: &[MetricsQueryRow],
) -> Vec<InstanceMetric> {
    let throttled: BTreeMap<(String, Option<String>), InstanceSeries> =
        series::per_instance(throttled_rows)
            .into_iter()
            .map(|s| (s.key(), s))
            .collect();
    series::per_instance(period_rows)
        .into_iter()
        .map(|periods| {
            let percents = throttled
                .get(&periods.key())
                .map(|throttled| series::percent_rates(throttled, &periods))
                .unwrap_or_default();
            InstanceMetric {
                latest: last_value(&percents),
                rate: None,
                trend: percents,
                instance: periods.instance,
                node: periods.node,
                series: periods.series_count,
                quantiles: Vec::new(),
            }
        })
        .collect()
}

/// Per-instance lines for a gauge or counter.
pub fn instance_metrics(kind: MetricType, rows: &[MetricsQueryRow]) -> Vec<InstanceMetric> {
    series::per_instance(rows)
        .into_iter()
        .map(|instance| {
            let (rate, trend) = match kind {
                MetricType::Counter => {
                    let rates = series::rates(&instance.points);
                    (rates.last().map(|(_, rate)| *rate), rates)
                }
                _ => (None, instance.points.clone()),
            };
            InstanceMetric {
                latest: last_value(&instance.points),
                instance: instance.instance,
                node: instance.node,
                series: instance.series_count,
                rate,
                trend,
                quantiles: Vec::new(),
            }
        })
        .collect()
}

/// How much a counter grew over all its points, counting each restart
/// from zero as [`series::rates`] does.
fn window_increase(points: &[Point]) -> f64 {
    points
        .windows(2)
        .map(|pair| {
            let (before, value) = (pair[0].1, pair[1].1);
            if value >= before {
                value - before
            } else {
                value
            }
        })
        .sum()
}

/// Per-instance lines for a histogram, from its `_sum`, `_count` and
/// `_bucket` rows: the mean observation and `quantiles` (0 to 1) over the
/// whole window, observations per second over the newest interval, and a
/// trend of the mean per interval. Without buckets (a summary), each
/// quantile's value is `None`.
pub fn histogram_instances(
    sum_rows: &[MetricsQueryRow],
    count_rows: &[MetricsQueryRow],
    bucket_rows: &[MetricsQueryRow],
    quantiles: &[f64],
) -> Vec<InstanceMetric> {
    let sums: BTreeMap<(String, Option<String>), InstanceSeries> = series::per_instance(sum_rows)
        .into_iter()
        .map(|s| (s.key(), s))
        .collect();
    let buckets: BTreeMap<(String, Option<String>), Vec<series::Bucket>> =
        series::bucket_increases(bucket_rows)
            .into_iter()
            .map(|histogram| (histogram.key(), histogram.window()))
            .collect();
    series::per_instance(count_rows)
        .into_iter()
        .map(|count| {
            let count_rates = series::rates(&count.points);
            let sum = sums.get(&count.key());
            let means = sum
                .map(|sum| series::ratio(&series::rates(&sum.points), &count_rates))
                .unwrap_or_default();
            let observed = window_increase(&count.points);
            let mean = sum
                .map(|sum| window_increase(&sum.points))
                .filter(|_| observed > 0.0)
                .map(|total| total / observed);
            let instance_buckets = buckets.get(&count.key()).cloned().unwrap_or_default();
            InstanceMetric {
                latest: mean,
                rate: count_rates.last().map(|(_, rate)| *rate),
                trend: means,
                quantiles: series::quantiles(quantiles, &instance_buckets),
                instance: count.instance,
                node: count.node,
                series: count.series_count,
            }
        })
        .collect()
}

/// A number short enough for a table column.
fn format_number(value: f64) -> String {
    let magnitude = value.abs();
    if magnitude >= 1e9 {
        format!("{:.1}G", value / 1e9)
    } else if magnitude >= 1e6 {
        format!("{:.1}M", value / 1e6)
    } else if magnitude >= 1e4 {
        format!("{:.1}k", value / 1e3)
    } else if value.fract() == 0.0 {
        format!("{value:.0}")
    } else if magnitude >= 100.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.2}")
    }
}

/// A per-second rate: two decimals while small, so 7/s and 7.5/s line up,
/// then the same short form as other numbers.
pub(crate) fn format_rate(rate: f64) -> String {
    if rate.abs() < 100.0 {
        format!("{rate:.2}")
    } else {
        format_number(rate)
    }
}

/// A percentage, one decimal place.
fn format_percent(value: f64) -> String {
    format!("{value:.1}%")
}

/// A duration in seconds as µs, ms or s.
fn format_seconds(seconds: f64) -> String {
    if seconds >= 1.0 {
        format!("{seconds:.2}s")
    } else if seconds >= 0.001 {
        format!("{:.1}ms", seconds * 1e3)
    } else {
        format!("{:.0}µs", seconds * 1e6)
    }
}

/// An observation in the histogram's unit: seconds by the naming
/// convention (`_seconds`), anything else as a plain number.
pub(crate) fn format_observation(name: &str, value: f64) -> String {
    if name.ends_with("_seconds") {
        format_seconds(value)
    } else {
        format_number(value)
    }
}

fn format_summary_value(summary: &MetricSummary) -> String {
    let Some(value) = summary.value else {
        return "-".to_string();
    };
    match summary.kind {
        MetricType::Gauge => format_number(value),
        MetricType::Counter => format!("{}/s", format_rate(value)),
        MetricType::Histogram => {
            let mut text = format!("mean {}", format_observation(&summary.name, value));
            for quantile in &summary.quantiles {
                let _ = write!(
                    text,
                    "  {} {}",
                    series::quantile_label(quantile.q),
                    quantile
                        .value
                        .map_or_else(|| "-".to_string(), |v| format_observation(&summary.name, v))
                );
            }
            // The rate the percentiles were measured at: for a latency
            // histogram, the request rate (#2849).
            if let Some(rate) = summary.rate {
                let _ = write!(text, "  at {}/s", format_rate(rate));
            }
            text
        }
        MetricType::Ratio => format_percent(value),
    }
}

/// The overview table.
pub fn render_overview(
    namespace: &str,
    app: &str,
    since: &str,
    summaries: &[MetricSummary],
) -> String {
    if summaries.is_empty() {
        return format!(
            "no metrics for {namespace}/{app} in the last {since}; does the app declare \
             `metrics = {{}}` (or prometheus.io/scrape)?\n"
        );
    }
    let width = summaries
        .iter()
        .map(|summary| summary.name.len())
        .max()
        .unwrap_or(0)
        .max("METRIC".len());
    let mut output = format!(
        "{:<width$}  {:<9}  {:>6}  {:>9}  VALUE\n",
        "METRIC", "TYPE", "SERIES", "INSTANCES"
    );
    for summary in summaries {
        let _ = writeln!(
            output,
            "{:<width$}  {:<9}  {:>6}  {:>9}  {}",
            summary.name,
            summary.kind.as_str(),
            summary.series,
            summary.instances,
            format_summary_value(summary)
        );
    }
    output
}

/// The `--name` table: one line per instance plus a total.
pub fn render_detail(
    namespace: &str,
    app: &str,
    name: &str,
    since: &str,
    kind: MetricType,
    instances: &[InstanceMetric],
) -> String {
    if instances.is_empty() {
        return format!("no samples of {name} for {namespace}/{app} in the last {since}\n");
    }
    let (latest_header, rate_header) = match kind {
        MetricType::Histogram => ("MEAN", "OBS/S"),
        MetricType::Ratio => ("PERCENT", "RATE/S"),
        _ => ("LATEST", "RATE/S"),
    };
    let latest = |value: Option<f64>| match (value, kind) {
        (None, _) => "-".to_string(),
        (Some(value), MetricType::Histogram) => format_observation(name, value),
        (Some(value), MetricType::Ratio) => format_percent(value),
        (Some(value), _) => format_number(value),
    };
    let rate = |value: Option<f64>| value.map_or_else(|| "-".to_string(), format_rate);
    let instance_width = instances
        .iter()
        .map(|i| i.instance.len())
        .max()
        .unwrap_or(0)
        .max("INSTANCE".len());
    let node_width = instances
        .iter()
        .map(|i| i.node.as_deref().unwrap_or("-").len())
        .max()
        .unwrap_or(0)
        .max("NODE".len());

    // Every instance of one histogram is asked the same quantiles.
    let quantile_headers: Vec<String> = instances
        .first()
        .map(|instance| {
            instance
                .quantiles
                .iter()
                .map(|quantile| series::quantile_label(quantile.q).to_uppercase())
                .collect()
        })
        .unwrap_or_default();
    let quantile_cells = |instance: &InstanceMetric| -> String {
        instance
            .quantiles
            .iter()
            .map(|quantile| format!("{:>9}  ", latest(quantile.value)))
            .collect()
    };

    let mut output = format!(
        "{namespace}/{app} {name} ({}, last {since})\n",
        kind.as_str()
    );
    let _ = writeln!(
        output,
        "{:<instance_width$}  {:<node_width$}  {:>6}  {:>9}  {}{:>8}  TREND",
        "INSTANCE",
        "NODE",
        "SERIES",
        latest_header,
        quantile_headers
            .iter()
            .map(|header| format!("{header:>9}  "))
            .collect::<String>(),
        rate_header
    );
    for instance in instances {
        let values: Vec<f64> = instance
            .trend
            .iter()
            .rev()
            .take(SPARKLINE_WIDTH)
            .rev()
            .map(|(_, value)| *value)
            .collect();
        let _ = writeln!(
            output,
            "{:<instance_width$}  {:<node_width$}  {:>6}  {:>9}  {}{:>8}  {}",
            instance.instance,
            instance.node.as_deref().unwrap_or("-"),
            instance.series,
            latest(instance.latest),
            quantile_cells(instance),
            rate(instance.rate),
            sparkline(&values)
        );
    }
    // Means and percents don't add up across instances.
    if instances.len() > 1 && !matches!(kind, MetricType::Histogram | MetricType::Ratio) {
        let _ = writeln!(
            output,
            "{:<instance_width$}  {:<node_width$}  {:>6}  {:>9}  {:>8}",
            "total",
            "",
            instances.iter().map(|i| i.series).sum::<usize>(),
            latest(sum_present(instances.iter().map(|i| i.latest))),
            rate(sum_present(instances.iter().map(|i| i.rate))),
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(timestamp: u64, name: &str, instance: &str, extra: &str, value: f64) -> MetricsQueryRow {
        let node = if instance.ends_with('0') {
            "node-a"
        } else {
            "node-b"
        };
        MetricsQueryRow {
            timestamp,
            metric_name: name.to_string(),
            labels: format!(
                r#"{{"app":"default/web","instance":"{instance}","node":"{node}"{extra}}}"#
            ),
            value,
        }
    }

    /// Two scrapes, ten seconds apart, of two instances.
    fn fixture() -> Vec<MetricsQueryRow> {
        let mut rows = Vec::new();
        for (instance, offset) in [("default__web-0", 0.0), ("default__web-1", 100.0)] {
            for (at, step) in [(100, 0.0), (110, 1.0)] {
                rows.push(row(
                    at,
                    "http_requests_total",
                    instance,
                    r#","status":"200""#,
                    offset + 40.0 * step,
                ));
                rows.push(row(
                    at,
                    "http_requests_total",
                    instance,
                    r#","status":"500""#,
                    2.0 * step,
                ));
                for (le, observed) in [("0.1", 40.0), ("0.5", 41.0), ("+Inf", 42.0)] {
                    rows.push(row(
                        at,
                        "http_request_duration_seconds_bucket",
                        instance,
                        &format!(r#","le":"{le}""#),
                        offset + observed * step,
                    ));
                }
                rows.push(row(
                    at,
                    "http_request_duration_seconds_sum",
                    instance,
                    "",
                    0.5 * step,
                ));
                rows.push(row(
                    at,
                    "http_request_duration_seconds_count",
                    instance,
                    "",
                    offset + 42.0 * step,
                ));
                rows.push(row(at, "up", instance, "", 1.0));
                rows.push(row(
                    at,
                    "process_memory_bytes",
                    instance,
                    "",
                    52_428_800.0 + step,
                ));
            }
        }
        rows
    }

    #[test]
    fn the_overview_lists_each_metric_once_with_one_number() {
        let summaries = summarise(&fixture(), &series::DEFAULT_QUANTILES);
        insta::assert_snapshot!(render_overview("default", "web", "15m", &summaries));
    }

    #[test]
    fn counters_are_summed_rates_and_histograms_are_means() {
        let summaries = summarise(&fixture(), &series::DEFAULT_QUANTILES);
        let by_name = |name: &str| summaries.iter().find(|s| s.name == name).unwrap();
        let requests = by_name("http_requests_total");
        assert_eq!(requests.kind, MetricType::Counter);
        // Each instance grew by 42 in 10 s.
        assert_eq!(requests.value, Some(8.4));
        assert_eq!(requests.series, 4);
        assert_eq!(requests.instances, 2);
        let latency = by_name("http_request_duration_seconds");
        assert_eq!(latency.kind, MetricType::Histogram);
        // 1 s of latency over 84 requests.
        assert!((latency.value.unwrap() - 1.0 / 84.0).abs() < 1e-9);
        // #2849: and the rate those requests came in at, beside it.
        assert_eq!(latency.rate, Some(8.4));
        assert_eq!(by_name("up").rate, None);
        assert_eq!(by_name("up").value, Some(2.0));
        assert!(
            !summaries.iter().any(|s| s.name.ends_with("_bucket")),
            "histogram parts are folded into one line"
        );
    }

    #[test]
    fn the_detail_view_shows_each_instance_with_a_rate_and_sparkline() {
        let rows: Vec<MetricsQueryRow> = (0..6u64)
            .flat_map(|step| {
                [
                    row(
                        100 + step * 10,
                        "http_requests_total",
                        "default__web-0",
                        "",
                        (step * step * 10) as f64,
                    ),
                    row(
                        105 + step * 10,
                        "http_requests_total",
                        "default__web-1",
                        "",
                        (step * 20) as f64,
                    ),
                ]
            })
            .collect();
        let instances = instance_metrics(MetricType::Counter, &rows);
        insta::assert_snapshot!(render_detail(
            "default",
            "web",
            "http_requests_total",
            "15m",
            MetricType::Counter,
            &instances
        ));
    }

    #[test]
    fn a_histogram_by_its_base_name_shows_mean_latency_per_instance() {
        let rows = fixture();
        let pick = |name: &str| -> Vec<MetricsQueryRow> {
            rows.iter()
                .filter(|row| row.metric_name == name)
                .cloned()
                .collect()
        };
        let instances = histogram_instances(
            &pick("http_request_duration_seconds_sum"),
            &pick("http_request_duration_seconds_count"),
            &pick("http_request_duration_seconds_bucket"),
            &series::DEFAULT_QUANTILES,
        );
        insta::assert_snapshot!(render_detail(
            "default",
            "web",
            "http_request_duration_seconds",
            "15m",
            MetricType::Histogram,
            &instances
        ));
    }

    /// Z6.7: every node numbers its own replicas from 0.
    #[test]
    fn replicas_numbered_alike_on_different_nodes_count_as_separate_instances() {
        let rows: Vec<MetricsQueryRow> = ["n1", "n2", "n3"]
            .iter()
            .flat_map(|node| {
                (0..2u64).map(move |step| MetricsQueryRow {
                    timestamp: 10 + step * 10,
                    metric_name: "http_requests_total".to_string(),
                    labels: format!(r#"{{"instance":"default__frontend-0","node":"{node}"}}"#),
                    value: (step * 50) as f64,
                })
            })
            .collect();
        let summaries = summarise(&rows, &series::DEFAULT_QUANTILES);
        assert_eq!(summaries[0].instances, 3);
        assert_eq!(summaries[0].value, Some(15.0));
        let detail = instance_metrics(MetricType::Counter, &rows);
        let nodes: Vec<_> = detail.iter().map(|line| line.node.as_deref()).collect();
        assert_eq!(nodes, [Some("n1"), Some("n2"), Some("n3")]);
    }

    /// The collector's CFS counters for two instances over two ticks: web-0
    /// throttled in 30 of 100 periods, web-1 in 10 of 100.
    fn throttling_rows() -> Vec<MetricsQueryRow> {
        let mut rows = Vec::new();
        for (instance, throttled) in [("default__web-0", 30.0), ("default__web-1", 10.0)] {
            for (at, step) in [(100, 0.0), (110, 1.0)] {
                rows.push(row(
                    at,
                    "process_cpu_periods_total",
                    instance,
                    "",
                    500.0 + 100.0 * step,
                ));
                rows.push(row(
                    at,
                    "process_cpu_throttled_periods_total",
                    instance,
                    "",
                    50.0 + throttled * step,
                ));
                rows.push(row(
                    at,
                    "process_cpu_throttled_seconds_total",
                    instance,
                    "",
                    2.0 + 0.5 * step,
                ));
            }
        }
        rows
    }

    /// #2847: the overview lists the stored counters and one derived line,
    /// the share of all the app's periods that were throttled.
    #[test]
    fn the_overview_derives_the_throttled_percent_from_the_period_counters() {
        let summaries = summarise(&throttling_rows(), &series::DEFAULT_QUANTILES);
        let throttled = summaries
            .iter()
            .find(|s| s.name == series::CPU_THROTTLED_PERCENT)
            .unwrap();
        assert_eq!(throttled.kind, MetricType::Ratio);
        assert_eq!(throttled.instances, 2);
        assert_eq!(throttled.value, Some(20.0));
        let seconds = summaries
            .iter()
            .find(|s| s.name == "process_cpu_throttled_seconds_total")
            .unwrap();
        assert_eq!(seconds.kind, MetricType::Counter);
        // Each instance throttled half a second over ten: 0.05 s/s.
        assert_eq!(seconds.value, Some(0.1));
        insta::assert_snapshot!(render_overview("default", "web", "15m", &summaries));
    }

    #[test]
    fn the_throttled_percent_by_name_shows_each_instance() {
        let rows = throttling_rows();
        let pick = |name: &str| -> Vec<MetricsQueryRow> {
            rows.iter()
                .filter(|row| row.metric_name == name)
                .cloned()
                .collect()
        };
        let instances = throttled_instances(
            &pick("process_cpu_throttled_periods_total"),
            &pick("process_cpu_periods_total"),
        );
        let latest: Vec<Option<f64>> = instances.iter().map(|i| i.latest).collect();
        assert_eq!(latest, [Some(30.0), Some(10.0)]);
        insta::assert_snapshot!(render_detail(
            "default",
            "web",
            series::CPU_THROTTLED_PERCENT,
            "15m",
            MetricType::Ratio,
            &instances
        ));
    }

    /// #2848: the overview's percentiles come from every instance's
    /// buckets added together over the newest interval. 80 of the 84
    /// requests took 100 ms or less and 82 took 500 ms or less, so p99 is
    /// in the `+Inf` bucket and reads as the highest finite bound.
    #[test]
    fn the_overview_shows_histogram_percentiles_from_the_buckets() {
        let summaries = summarise(&fixture(), &series::DEFAULT_QUANTILES);
        let latency = summaries
            .iter()
            .find(|s| s.name == "http_request_duration_seconds")
            .unwrap();
        let values: Vec<(f64, Option<f64>)> =
            latency.quantiles.iter().map(|q| (q.q, q.value)).collect();
        assert_eq!(values.len(), 3);
        assert_eq!(values[0].0, 0.5);
        assert!((values[0].1.unwrap() - 0.1 * 42.0 / 80.0).abs() < 1e-12);
        assert!((values[1].1.unwrap() - 0.1 * 79.8 / 80.0).abs() < 1e-12);
        assert_eq!(values[2], (0.99, Some(0.5)));
        let requests = summaries
            .iter()
            .find(|s| s.name == "http_requests_total")
            .unwrap();
        assert!(requests.quantiles.is_empty());
    }

    fn histogram_fixture_instances(quantiles: &[f64]) -> Vec<InstanceMetric> {
        let rows = fixture();
        let pick = |name: &str| -> Vec<MetricsQueryRow> {
            rows.iter()
                .filter(|row| row.metric_name == name)
                .cloned()
                .collect()
        };
        histogram_instances(
            &pick("http_request_duration_seconds_sum"),
            &pick("http_request_duration_seconds_count"),
            &pick("http_request_duration_seconds_bucket"),
            quantiles,
        )
    }

    /// #2848: `-o json` carries each instance's percentiles.
    #[test]
    fn json_output_carries_the_quantiles() {
        let instances = histogram_fixture_instances(&series::DEFAULT_QUANTILES);
        let json = serde_json::to_value(&instances).unwrap();
        let quantiles = &json[0]["quantiles"];
        assert_eq!(quantiles[0]["q"], 0.5);
        assert_eq!(quantiles[2]["q"], 0.99);
        assert_eq!(quantiles[2]["value"], 0.5);
        let summaries = summarise(&fixture(), &series::DEFAULT_QUANTILES);
        let json = serde_json::to_value(&summaries).unwrap();
        let latency = json
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "http_request_duration_seconds")
            .unwrap();
        assert_eq!(latency["quantiles"].as_array().unwrap().len(), 3);
        let up = json
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "up")
            .unwrap();
        assert!(up.get("quantiles").is_none(), "only histograms have them");
    }

    /// `--quantile 0.999` replaces the default three columns.
    #[test]
    fn a_chosen_quantile_replaces_the_default_columns() {
        let instances = histogram_fixture_instances(&[0.999]);
        insta::assert_snapshot!(render_detail(
            "default",
            "web",
            "http_request_duration_seconds",
            "15m",
            MetricType::Histogram,
            &instances
        ));
    }

    /// A summary has `_sum` and `_count` but no buckets: its percentiles
    /// read as `-`, not as zero.
    #[test]
    fn a_histogram_without_buckets_shows_no_percentiles() {
        let rows = fixture();
        let pick = |name: &str| -> Vec<MetricsQueryRow> {
            rows.iter()
                .filter(|row| row.metric_name == name)
                .cloned()
                .collect()
        };
        let instances = histogram_instances(
            &pick("http_request_duration_seconds_sum"),
            &pick("http_request_duration_seconds_count"),
            &[],
            &series::DEFAULT_QUANTILES,
        );
        assert!(instances[0].quantiles.iter().all(|q| q.value.is_none()));
        let output = render_detail(
            "default",
            "web",
            "http_request_duration_seconds",
            "15m",
            MetricType::Histogram,
            &instances,
        );
        assert!(output.contains("P99"), "{output}");
    }

    /// Requests a second in each minute of [`load_rows`]: quiet, then
    /// busier, then a plateau at 40 where every request is slow.
    const LOAD_SCHEDULE: [f64; 11] = [
        5.0, 5.0, 10.0, 10.0, 20.0, 20.0, 40.0, 40.0, 40.0, 40.0, 40.0,
    ];

    /// Ten minutes of two instances' latency buckets, scraped every 15 s,
    /// sharing the load half and half. Requests take 20 ms below 40 req/s
    /// and 800 ms at 40.
    fn load_rows() -> Vec<MetricsQueryRow> {
        let bounds = ["0.025", "0.1", "1", "+Inf"];
        let mut totals = [[0.0_f64; 4]; 2];
        let mut rows = Vec::new();
        for at in (0..=600u64).step_by(15) {
            let rate = LOAD_SCHEDULE[(at / 60) as usize];
            let latency = if rate >= 40.0 { 0.8 } else { 0.02 };
            for (index, instance) in ["default__web-0", "default__web-1"].iter().enumerate() {
                for (bucket, le) in bounds.iter().enumerate() {
                    let bound: f64 = le.parse().unwrap_or(f64::INFINITY);
                    if at > 0 && latency <= bound {
                        totals[index][bucket] += rate * 15.0 / 2.0;
                    }
                    rows.push(row(
                        at,
                        "http_request_duration_seconds_bucket",
                        instance,
                        &format!(r#","le":"{le}""#),
                        totals[index][bucket],
                    ));
                }
            }
        }
        rows
    }

    /// #2849: the window's whole minutes by request rate, with the knee
    /// at 40 req/s in the top band.
    #[test]
    fn latency_by_load_groups_whole_minutes_into_rate_bands() {
        let result = by_load(
            "http_request_duration_seconds",
            &load_rows(),
            (30, 600),
            &load::LOAD_QUANTILES,
        );
        // Minute 0 opened before the window did; minute 10 hasn't ended.
        assert_eq!(result.minutes, 9);
        let minutes: Vec<usize> = result.bands.iter().map(|band| band.minutes).collect();
        assert_eq!(minutes, vec![3, 0, 2, 0, 4]);
        assert_eq!((result.bands[0].low, result.bands[4].high), (5.0, 40.0));
        // Every minute's requests are counted: 60 s at its rate.
        assert_eq!(result.bands[4].requests, 4.0 * 40.0 * 60.0);
        let p99 = |index: usize| result.bands[index].quantiles[1].value.unwrap();
        assert!(p99(0) < 0.025 && p99(4) > 0.9, "{result:?}");
        insta::assert_snapshot!(render_by_load("default", "web", "10m", &result));
    }

    #[test]
    fn latency_by_load_json_carries_each_bands_rates_and_quantiles() {
        let result = by_load(
            "http_request_duration_seconds",
            &load_rows(),
            (30, 600),
            &load::LOAD_QUANTILES,
        );
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["metric"], "http_request_duration_seconds");
        assert_eq!(json["minutes"], 9);
        let top = &json["bands"][4];
        assert_eq!(top["high"], 40.0);
        assert_eq!(top["minutes"], 4);
        assert_eq!(top["quantiles"][1]["q"], 0.99);
        assert_eq!(
            json["bands"][1]["quantiles"][0]["value"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn latency_by_load_without_requests_says_so() {
        let result = by_load("http_request_duration_seconds", &[], (0, 600), &[0.99]);
        assert!(result.bands.is_empty());
        let output = render_by_load("default", "web", "15m", &result);
        assert!(
            output.starts_with("no requests in http_request_duration_seconds"),
            "{output}"
        );
    }

    #[test]
    fn quantile_flags_take_a_number_from_zero_to_one() {
        assert_eq!(parse_quantile("0.99"), Ok(0.99));
        assert_eq!(parse_quantile("1"), Ok(1.0));
        assert!(parse_quantile("99").unwrap_err().contains("outside 0 to 1"));
        assert!(parse_quantile("p99").unwrap_err().contains("not a number"));
        assert!(parse_quantile("NaN").is_err());
    }

    #[test]
    fn nothing_scraped_says_what_to_check() {
        let output = render_overview("default", "web", "15m", &[]);
        assert!(output.contains("metrics = {}"), "{output}");
    }

    #[test]
    fn numbers_and_durations_fit_a_column() {
        assert_eq!(format_number(3.0), "3");
        assert_eq!(format_number(8.4), "8.40");
        assert_eq!(format_number(52_428_801.0), "52.4M");
        assert_eq!(format_seconds(0.0119), "11.9ms");
        assert_eq!(format_seconds(2.0), "2.00s");
        assert_eq!(format_seconds(0.00025), "250µs");
    }
}
