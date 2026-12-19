//! `relish top`: every workload in the cluster with its latest CPU and memory,
//! and how much of the time it ran into its CPU limit.
//!
//! Each node already samples `process_cpu_percent` and `process_memory_bytes`
//! for its own instances into its own Mayo store, labelled with the app and
//! the host PID. PIDs only mean something on the node that owns them, so each
//! node joins its own statuses to its own samples, and the node the CLI talks
//! to merges the finished rows. That keeps a PID from one VM ever being
//! matched against a sample from another.
//!
//! An instance of an app that exports a latency histogram also gets its
//! request rate and p50 and p99 over the same window (#2849): the
//! histogram's `+Inf` bucket counts the requests it timed, so the rate
//! and the percentiles describe the same requests, side by side.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use super::agent::InstanceStatus;

/// Metric holding a process's CPU use, in percent of one core.
pub const CPU_METRIC: &str = "process_cpu_percent";
/// Metric holding a process's resident memory, in bytes.
pub const MEMORY_METRIC: &str = "process_memory_bytes";
/// Counter of an instance's CFS periods, for the throttled column.
pub const PERIODS_METRIC: &str = crate::mayo::collector::CPU_PERIODS_METRIC;
/// Counter of an instance's throttled CFS periods.
pub const THROTTLED_PERIODS_METRIC: &str = crate::mayo::collector::CPU_THROTTLED_PERIODS_METRIC;

/// How far back a node looks for a workload's latest sample.
pub const USAGE_WINDOW_SECS: u64 = 120;

/// The window a node reads for `relish top`: [`USAGE_WINDOW_SECS`], or
/// three app scrapes when they're further apart, since a request rate
/// needs two intervals after the first sample (#2849).
pub fn usage_window_secs(app_scrape_interval_secs: u64) -> u64 {
    USAGE_WINDOW_SECS.max(app_scrape_interval_secs.saturating_mul(3))
}

/// One workload instance with its node and latest resource use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopRow {
    /// Node that runs the instance.
    pub node: String,
    /// The instance's status on that node.
    #[serde(flatten)]
    pub instance: InstanceStatus,
    /// Latest CPU use, in percent of one core; `None` before the first sample.
    pub cpu_percent: Option<f64>,
    /// Latest resident memory in bytes; `None` before the first sample.
    pub memory_bytes: Option<u64>,
    /// Percent of the instance's CFS periods throttled between its two
    /// newest samples; `None` without two samples or without a cgroup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_throttled_percent: Option<f64>,
    /// For a job row: how many of its tasks run on this node now. A job
    /// row stands for every running attempt of one definition and profile
    /// on the node, never one row per task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<u64>,
    /// The instance's request rate beside its latency percentiles, from
    /// its app's latency histogram (#2849); `None` when the app exports
    /// none or it has fewer than three samples in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<TopLatency>,
}

/// An instance's request rate and latency percentiles over the window,
/// all from its latency histogram, so they describe the same requests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopLatency {
    /// The histogram read, by its base name; its unit is in the name
    /// (`_seconds`).
    pub metric: String,
    /// Requests the histogram timed, per second.
    pub requests_per_second: f64,
    /// Median latency, in the histogram's unit; `None` with no requests.
    pub p50: Option<f64>,
    /// 99th-percentile latency, in the histogram's unit; `None` with no
    /// requests.
    pub p99: Option<f64>,
}

/// Each instance's [`TopLatency`] from this node's stored `_bucket` rows,
/// keyed by namespace, app and instance id. Each app's latency histogram
/// is picked as `/v1/diagnostics` picks it. The `node` label is ignored:
/// the store is this node's own, so every row is from here.
pub fn latest_latency(
    rows: &[(u64, String, String, f64)],
) -> HashMap<(String, String, String), TopLatency> {
    let mut latency = HashMap::new();
    for app in crate::bun::diagnostics::app_latency_histograms(rows) {
        for histogram in &app.instances {
            let Some((rate, buckets)) = crate::mayo::load::recent_rate(histogram) else {
                continue;
            };
            let [p50, p99] = crate::mayo::load::LOAD_QUANTILES
                .map(|q| crate::mayo::series::histogram_quantile(q, &buckets));
            latency.insert(
                (
                    app.namespace.clone(),
                    app.app.clone(),
                    histogram.instance.clone(),
                ),
                TopLatency {
                    metric: app.metric.clone(),
                    requests_per_second: rate,
                    p50,
                    p99,
                },
            );
        }
    }
    latency
}

/// Give each row its instance's latency, matched by namespace, app and
/// instance id. Job rows have none.
pub fn add_latency(rows: &mut [TopRow], latency: &HashMap<(String, String, String), TopLatency>) {
    for row in rows.iter_mut().filter(|row| row.tasks.is_none()) {
        let key = (
            row.instance.namespace.clone(),
            row.instance.app_name.clone(),
            row.instance.id.clone(),
        );
        row.latency = latency.get(&key).cloned();
    }
}

/// Every node's rows, plus one message per node that didn't answer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterTop {
    /// Rows sorted by node, namespace and instance id.
    pub rows: Vec<TopRow>,
    /// Nodes whose rows are missing, and why.
    pub warnings: Vec<String>,
}

/// Latest CPU and memory sample for one process.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    /// Latest `process_cpu_percent`.
    pub cpu_percent: Option<f64>,
    /// Latest `process_memory_bytes`.
    pub memory_bytes: Option<u64>,
    /// Percent of CFS periods throttled between the two newest samples of
    /// the period counters.
    pub cpu_throttled_percent: Option<f64>,
}

/// A counter's two newest samples, newest first, by timestamp.
#[derive(Debug, Clone, Copy, Default)]
struct NewestTwo {
    newest: Option<(u64, f64)>,
    before: Option<(u64, f64)>,
}

impl NewestTwo {
    fn offer(&mut self, timestamp: u64, value: f64) {
        match self.newest {
            Some((at, _)) if timestamp == at => {}
            Some((at, _)) if timestamp < at => {
                if self
                    .before
                    .is_none_or(|(before_at, _)| timestamp > before_at)
                {
                    self.before = Some((timestamp, value));
                }
            }
            _ => {
                self.before = self.newest;
                self.newest = Some((timestamp, value));
            }
        }
    }

    /// The increase between the two samples, if both are there and the
    /// counter didn't reset between them.
    fn increase(&self) -> Option<(u64, u64, f64)> {
        let ((at, value), (before_at, before)) = (self.newest?, self.before?);
        (value >= before).then_some((before_at, at, value - before))
    }
}

/// Percent of periods throttled between the two newest samples of both
/// counters, when they cover the same interval. No periods in it means no
/// throttling.
fn throttled_percent(periods: &NewestTwo, throttled: &NewestTwo) -> Option<f64> {
    let (periods_from, periods_to, periods) = periods.increase()?;
    let (throttled_from, throttled_to, throttled) = throttled.increase()?;
    if (periods_from, periods_to) != (throttled_from, throttled_to) {
        return None;
    }
    if periods == 0.0 {
        return Some(0.0);
    }
    Some((throttled / periods * 100.0).min(100.0))
}

/// Reduce `(timestamp, metric, labels JSON, value)` rows to the latest sample
/// of each metric per `(app label, pid)`, and the throttled percent over the
/// newest interval of the period counters.
pub fn latest_usage(rows: &[(u64, String, String, f64)]) -> HashMap<(String, u32), Usage> {
    let mut counters: HashMap<(String, u32), (NewestTwo, NewestTwo)> = HashMap::new();
    let mut latest: HashMap<(String, u32), (u64, u64, Usage)> = HashMap::new();
    for (timestamp, metric, labels, value) in rows {
        let Ok(labels) = serde_json::from_str::<BTreeMap<String, String>>(labels) else {
            continue;
        };
        let (Some(app), Some(pid)) = (
            labels.get("app"),
            labels.get("pid").and_then(|pid| pid.parse::<u32>().ok()),
        ) else {
            continue;
        };
        if metric == PERIODS_METRIC || metric == THROTTLED_PERIODS_METRIC {
            let (periods, throttled) = counters.entry((app.clone(), pid)).or_default();
            let counter = if metric == PERIODS_METRIC {
                periods
            } else {
                throttled
            };
            counter.offer(*timestamp, *value);
            continue;
        }
        let entry = latest.entry((app.clone(), pid)).or_default();
        let (cpu_at, memory_at, usage) = entry;
        match metric.as_str() {
            CPU_METRIC if *timestamp >= *cpu_at => {
                *cpu_at = *timestamp;
                usage.cpu_percent = Some(*value);
            }
            MEMORY_METRIC if *timestamp >= *memory_at => {
                *memory_at = *timestamp;
                usage.memory_bytes = Some(value.max(0.0) as u64);
            }
            _ => {}
        }
    }
    for (key, (periods, throttled)) in counters {
        let usage = &mut latest.entry(key).or_default().2;
        usage.cpu_throttled_percent = throttled_percent(&periods, &throttled);
    }
    latest
        .into_iter()
        .map(|(key, (_, _, usage))| (key, usage))
        .collect()
}

/// Join one node's statuses to that node's usage samples.
pub fn node_rows(
    node: &str,
    statuses: Vec<InstanceStatus>,
    usage: &HashMap<(String, u32), Usage>,
) -> Vec<TopRow> {
    statuses
        .into_iter()
        .map(|instance| {
            let sample = instance
                .pid
                .and_then(|pid| {
                    usage.get(&(format!("{}/{}", instance.namespace, instance.app_name), pid))
                })
                .copied()
                .unwrap_or_default();
            TopRow {
                node: node.to_string(),
                instance,
                cpu_percent: sample.cpu_percent,
                memory_bytes: sample.memory_bytes,
                cpu_throttled_percent: sample.cpu_throttled_percent,
                tasks: None,
                latency: None,
            }
        })
        .collect()
}

/// Add one row per running job definition and profile on this node, from
/// the node's job telemetry. A singleton run already has its own `run-N`
/// row, so its usage fills that row instead of adding a second one.
pub fn add_job_rows(
    node: &str,
    rows: &mut Vec<TopRow>,
    running: BTreeMap<crate::mayo::job_metrics::JobLabels, u64>,
    usage: &BTreeMap<crate::mayo::job_metrics::JobLabels, crate::mayo::job_metrics::JobUsage>,
) {
    for (labels, tasks) in running {
        if tasks == 0 {
            continue;
        }
        let sample = usage.get(&labels).copied().unwrap_or_default();
        if let Some(singleton) = rows.iter_mut().find(|row| {
            row.tasks.is_none()
                && row.instance.id.starts_with("run-")
                && row.instance.app_name == labels.definition
                && row.instance.namespace == labels.namespace
        }) {
            singleton.cpu_percent = singleton.cpu_percent.or(sample.cpu_percent);
            singleton.memory_bytes = singleton.memory_bytes.or(sample.memory_bytes);
            continue;
        }
        let id = if labels.profile == crate::bun::task_array_leader::DEFAULT_PROFILE {
            "tasks".to_string()
        } else {
            format!("tasks/{}", labels.profile)
        };
        rows.push(TopRow {
            node: node.to_string(),
            instance: InstanceStatus {
                id,
                app_name: labels.definition,
                namespace: labels.namespace,
                state: "running".to_string(),
                restart_count: 0,
                host_port: None,
                exit_code: None,
                pid: None,
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: None,
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            },
            cpu_percent: sample.cpu_percent,
            memory_bytes: sample.memory_bytes,
            cpu_throttled_percent: None,
            tasks: Some(tasks),
            latency: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(app: &str, pid: u32) -> String {
        format!(r#"{{"app":"{app}","pid":"{pid}"}}"#)
    }

    fn status(id: &str, pid: Option<u32>) -> InstanceStatus {
        InstanceStatus {
            id: id.to_string(),
            app_name: "web".to_string(),
            namespace: "default".to_string(),
            state: "ready".to_string(),
            restart_count: 0,
            host_port: None,
            exit_code: None,
            pid,
            runtime_unknown: false,
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        }
    }

    #[test]
    fn the_newest_sample_of_each_metric_wins() {
        let rows = vec![
            (20, CPU_METRIC.to_string(), labels("default/web", 7), 40.0),
            (10, CPU_METRIC.to_string(), labels("default/web", 7), 90.0),
            (
                15,
                MEMORY_METRIC.to_string(),
                labels("default/web", 7),
                2048.0,
            ),
            (
                15,
                "node_cpu_usage_percent".to_string(),
                "{}".to_string(),
                5.0,
            ),
        ];
        let usage = latest_usage(&rows);
        assert_eq!(
            usage[&("default/web".to_string(), 7)],
            Usage {
                cpu_percent: Some(40.0),
                memory_bytes: Some(2048),
                cpu_throttled_percent: None,
            }
        );
        assert_eq!(usage.len(), 1);
    }

    fn counter(timestamp: u64, metric: &str, value: f64) -> (u64, String, String, f64) {
        (
            timestamp,
            metric.to_string(),
            labels("default/web", 7),
            value,
        )
    }

    /// #2847: throttled % is the share of CFS periods throttled between the
    /// two newest samples of the period counters, not since the start.
    #[test]
    fn throttled_percent_is_the_share_of_periods_throttled_between_the_last_two_samples() {
        let usage = latest_usage(&[
            counter(10, PERIODS_METRIC, 1000.0),
            counter(10, THROTTLED_PERIODS_METRIC, 900.0),
            counter(20, PERIODS_METRIC, 1100.0),
            counter(20, THROTTLED_PERIODS_METRIC, 900.0),
            counter(30, PERIODS_METRIC, 1200.0),
            counter(30, THROTTLED_PERIODS_METRIC, 925.0),
        ]);
        let usage = usage[&("default/web".to_string(), 7)];
        assert_eq!(usage.cpu_throttled_percent, Some(25.0));
    }

    /// One sample has no interval; a group that ran no periods (idle, or
    /// with no CPU limit) was throttled in none of them.
    #[test]
    fn throttled_percent_needs_two_samples_and_reads_zero_without_periods() {
        let one = latest_usage(&[
            counter(10, PERIODS_METRIC, 100.0),
            counter(10, THROTTLED_PERIODS_METRIC, 10.0),
        ]);
        assert_eq!(
            one[&("default/web".to_string(), 7)].cpu_throttled_percent,
            None
        );
        let idle = latest_usage(&[
            counter(10, PERIODS_METRIC, 0.0),
            counter(10, THROTTLED_PERIODS_METRIC, 0.0),
            counter(20, PERIODS_METRIC, 0.0),
            counter(20, THROTTLED_PERIODS_METRIC, 0.0),
        ]);
        assert_eq!(
            idle[&("default/web".to_string(), 7)].cpu_throttled_percent,
            Some(0.0)
        );
    }

    #[test]
    fn rows_carry_their_throttled_percent() {
        let usage = latest_usage(&[
            counter(10, PERIODS_METRIC, 0.0),
            counter(10, THROTTLED_PERIODS_METRIC, 0.0),
            counter(20, PERIODS_METRIC, 100.0),
            counter(20, THROTTLED_PERIODS_METRIC, 40.0),
        ]);
        let rows = node_rows("node-2", vec![status("default__web-0", Some(7))], &usage);
        assert_eq!(rows[0].cpu_throttled_percent, Some(40.0));
    }

    fn job(definition: &str, profile: &str) -> crate::mayo::job_metrics::JobLabels {
        crate::mayo::job_metrics::JobLabels {
            namespace: "default".into(),
            definition: definition.into(),
            profile: profile.into(),
        }
    }

    #[test]
    fn running_tasks_get_one_row_per_definition_and_profile() {
        let mut rows = node_rows(
            "node-2",
            vec![status("default__web-0", Some(7))],
            &HashMap::new(),
        );
        let usage = BTreeMap::from([(
            job("render", "default"),
            crate::mayo::job_metrics::JobUsage {
                running: 12,
                cpu_percent: Some(310.0),
                memory_bytes: Some(4 << 20),
            },
        )]);
        add_job_rows(
            "node-2",
            &mut rows,
            BTreeMap::from([
                (job("render", "default"), 12),
                (job("train", "gpu-heavy"), 3),
                (job("idle", "default"), 0),
            ]),
            &usage,
        );
        assert_eq!(rows.len(), 3, "{rows:?}");
        let render = rows
            .iter()
            .find(|row| row.instance.app_name == "render")
            .unwrap();
        assert_eq!(render.tasks, Some(12));
        assert_eq!(render.cpu_percent, Some(310.0));
        assert_eq!(render.instance.id, "tasks");
        let train = rows
            .iter()
            .find(|row| row.instance.app_name == "train")
            .unwrap();
        assert_eq!(train.instance.id, "tasks/gpu-heavy");
        assert_eq!(train.cpu_percent, None, "not measured yet");
    }

    #[test]
    fn a_singleton_run_keeps_its_row_and_gains_its_usage() {
        let mut singleton = status("run-9", None);
        singleton.app_name = "migrate".into();
        let mut rows = node_rows("node-2", vec![singleton], &HashMap::new());
        let usage = BTreeMap::from([(
            job("migrate", "default"),
            crate::mayo::job_metrics::JobUsage {
                running: 1,
                cpu_percent: Some(5.0),
                memory_bytes: Some(1024),
            },
        )]);
        add_job_rows(
            "node-2",
            &mut rows,
            BTreeMap::from([(job("migrate", "default"), 1)]),
            &usage,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].memory_bytes, Some(1024));
        assert_eq!(rows[0].tasks, None);
    }

    #[test]
    fn rows_match_samples_by_app_and_pid_and_leave_gaps_empty() {
        let usage = latest_usage(&[
            (1, CPU_METRIC.to_string(), labels("default/web", 7), 12.5),
            (1, CPU_METRIC.to_string(), labels("other/web", 8), 99.0),
        ]);
        let rows = node_rows(
            "node-2",
            vec![
                status("default__web-0", Some(7)),
                status("default__web-1", Some(8)),
                status("default__web-2", None),
            ],
            &usage,
        );
        assert_eq!(rows[0].node, "node-2");
        assert_eq!(rows[0].cpu_percent, Some(12.5));
        // Same PID, different namespace: not this instance's sample.
        assert_eq!(rows[1].cpu_percent, None);
        assert_eq!(rows[2].cpu_percent, None);
        assert_eq!(rows[2].memory_bytes, None);
    }

    /// #2849: three scrapes a minute apart need three minutes; the usual
    /// ten-second scrapes keep the two-minute window.
    #[test]
    fn the_window_holds_three_app_scrapes() {
        assert_eq!(usage_window_secs(0), 120);
        assert_eq!(usage_window_secs(10), 120);
        assert_eq!(usage_window_secs(60), 180);
    }

    fn bucket(
        at: u64,
        instance: &str,
        metric: &str,
        le: &str,
        value: f64,
    ) -> (u64, String, String, f64) {
        let labels = serde_json::json!({
            "app": "default/web", "namespace": "default", "instance": instance, "le": le,
        });
        (at, format!("{metric}_bucket"), labels.to_string(), value)
    }

    /// #2849: an instance's request rate sits beside its p50 and p99, all
    /// from its latency histogram; an instance with one interval has none.
    #[test]
    fn each_instance_gets_its_request_rate_beside_its_percentiles() {
        let latency = "http_request_duration_seconds";
        let mut rows = Vec::new();
        // web-0: 20 requests a second, 90% under 100 ms, over 20 s after
        // the first interval.
        for (at, fast, all) in [
            (0, 0.0, 0.0),
            (10, 90.0, 100.0),
            (20, 270.0, 300.0),
            (30, 450.0, 500.0),
        ] {
            rows.push(bucket(at, "default__web-0", latency, "0.1", fast));
            rows.push(bucket(at, "default__web-0", latency, "1", all));
            rows.push(bucket(at, "default__web-0", latency, "+Inf", all));
        }
        // web-1 has only two samples: one interval, too few to time.
        for (at, all) in [(20, 0.0), (30, 50.0)] {
            rows.push(bucket(at, "default__web-1", latency, "+Inf", all));
        }
        let latency = latest_latency(&rows);
        let key = |id: &str| ("default".to_string(), "web".to_string(), id.to_string());
        let web = &latency[&key("default__web-0")];
        assert_eq!(web.metric, "http_request_duration_seconds");
        assert_eq!(web.requests_per_second, 20.0);
        assert!(web.p50.is_some_and(|p50| p50 < 0.1), "{web:?}");
        assert!(web.p99.is_some_and(|p99| p99 > 0.1), "{web:?}");
        assert!(!latency.contains_key(&key("default__web-1")));

        let mut table = node_rows(
            "node-1",
            vec![
                status("default__web-0", Some(7)),
                status("default__web-1", Some(8)),
            ],
            &HashMap::new(),
        );
        add_latency(&mut table, &latency);
        assert_eq!(table[0].latency.as_ref(), Some(web));
        assert_eq!(table[1].latency, None);
    }
}
