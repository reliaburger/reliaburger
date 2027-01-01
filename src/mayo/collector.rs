//! System metrics collector.
//!
//! Uses the `sysinfo` crate for cross-platform CPU, memory, disk,
//! and network metrics. Works on both Linux and macOS without
//! platform-specific code.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sysinfo::{Disks, Networks, Pid, System};

use super::job_metrics::{CgroupCpu, CgroupReading};
use super::types::MetricKey;

/// How often an instance has restarted since this Bun took it on.
pub const INSTANCE_RESTARTS_METRIC: &str = "app_instance_restarts_total";

/// Counter of an instance's CFS bandwidth periods (`cpu.stat` `nr_periods`).
pub const CPU_PERIODS_METRIC: &str = "process_cpu_periods_total";
/// Counter of the periods in which an instance ran out of CPU quota
/// (`nr_throttled`).
pub const CPU_THROTTLED_PERIODS_METRIC: &str = "process_cpu_throttled_periods_total";
/// Counter of the time an instance spent throttled, in seconds summed over
/// CPUs (`throttled_usec`).
pub const CPU_THROTTLED_SECONDS_METRIC: &str = "process_cpu_throttled_seconds_total";

/// Collected metric: a key + value pair ready for insertion into MayoStore.
pub struct CollectedMetric {
    pub key: MetricKey,
    pub value: f64,
}

/// One running workload instance whose process the collector samples.
///
/// Borrows its strings from the agent's status list for the length of
/// one collection tick; the `'a` lifetime says it can't outlive them.
#[derive(Debug, Clone, Copy)]
pub struct InstanceProcess<'a> {
    /// Host PID, when the runtime reports one.
    pub pid: Option<u32>,
    /// Namespace the app lives in.
    pub namespace: &'a str,
    /// App name.
    pub app: &'a str,
    /// Instance id, e.g. `default__web-0`.
    pub instance: &'a str,
    /// The instance's cgroup v2 directory, when it may have one. The
    /// collector measures the instance there, every process in it, and
    /// falls back to `pid` when the directory can't be read.
    pub cgroup: Option<&'a Path>,
}

/// Collects system and per-process metrics via sysinfo.
pub struct SystemCollector {
    system: System,
    networks: Networks,
    disks: Disks,
}

impl SystemCollector {
    /// Create a new collector. Performs an initial refresh to establish
    /// baselines (CPU usage needs two measurements to compute deltas).
    pub fn new() -> Self {
        // sysinfo keeps each tracked process's /proc stat file open to save
        // syscalls, bounded only by RLIMIT_NOFILE, which Bun raises to about
        // a million. Open and close them per refresh instead.
        sysinfo::set_open_files_limit(0);
        let mut system = System::new_all();
        system.refresh_all();
        let networks = Networks::new_with_refreshed_list();
        let disks = Disks::new_with_refreshed_list();
        Self {
            system,
            networks,
            disks,
        }
    }

    /// Refresh all system data. Call this before collecting metrics.
    pub fn refresh(&mut self) {
        // `refresh_all` never forgets an exited process. On a node that
        // starts short-lived processes all day, that grew Bun past 950 MB
        // and 1,500 open files within half an hour in the V02 soak.
        self.system.refresh_memory();
        self.system.refresh_cpu_all();
        self.system
            .refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        self.networks.refresh(true);
        self.disks.refresh(true);
    }

    /// [`refresh`](Self::refresh) on a blocking thread, for async callers:
    /// it reads `/proc` for every process on the host and `statvfs`es every
    /// mount. The collector moves to that thread and comes back; the error
    /// is a panic there, which loses it.
    pub async fn refreshed(mut self) -> Result<Self, tokio::task::JoinError> {
        tokio::task::spawn_blocking(move || {
            self.refresh();
            self
        })
        .await
    }

    /// Collect node-level metrics (CPU, memory, disk, network).
    pub fn collect_node_metrics(&self) -> Vec<CollectedMetric> {
        let mut metrics = Vec::new();

        // CPU usage (global average across all cores)
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_cpu_usage_percent"),
            value: self.system.global_cpu_usage() as f64,
        });

        // Memory
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_memory_used_bytes"),
            value: self.system.used_memory() as f64,
        });
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_memory_total_bytes"),
            value: self.system.total_memory() as f64,
        });

        // Disk (sum across all disks)
        let mut disk_used: u64 = 0;
        let mut disk_total: u64 = 0;
        for disk in self.disks.list() {
            disk_total += disk.total_space();
            disk_used += disk.total_space() - disk.available_space();
        }
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_disk_used_bytes"),
            value: disk_used as f64,
        });
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_disk_total_bytes"),
            value: disk_total as f64,
        });

        // Network (sum across all interfaces)
        let mut rx_bytes: u64 = 0;
        let mut tx_bytes: u64 = 0;
        let mut rx_packets: u64 = 0;
        let mut tx_packets: u64 = 0;
        for data in self.networks.values() {
            rx_bytes += data.total_received();
            tx_bytes += data.total_transmitted();
            rx_packets += data.total_packets_received();
            tx_packets += data.total_packets_transmitted();
        }
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_network_rx_bytes"),
            value: rx_bytes as f64,
        });
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_network_tx_bytes"),
            value: tx_bytes as f64,
        });
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_network_rx_packets"),
            value: rx_packets as f64,
        });
        metrics.push(CollectedMetric {
            key: MetricKey::simple("node_network_tx_packets"),
            value: tx_packets as f64,
        });

        metrics
    }

    /// Collect per-app process metrics for a batch of running instances.
    ///
    /// Instances without a PID are skipped. An instance whose cgroup reads
    /// is measured there: `process_cpu_percent` is then the CPU of every
    /// process in it, and `process_memory_bytes` its `memory.current`.
    /// Runc's pid is its `runc run` launcher, which idles while the
    /// container works, so the pid alone never showed a busy container
    /// (#2722). `cgroups` keeps each group's last reading, since CPU
    /// is a difference of two; its CPU is missing on a group's first tick.
    /// Any other instance is measured by its process. Metrics are labelled
    /// `namespace/app` under the `app` key, the shape the per-app query
    /// endpoint and autoscaler filter on, plus `namespace`, `instance` and
    /// `node`, the same labels scraped app metrics carry, so a chart can
    /// draw one line per instance. Extracted from the collection loop in the
    /// `bun` binary so the labelling logic is testable rather than buried in
    /// un-reachable glue (OBS3).
    pub fn collect_instance_metrics(
        &self,
        instances: &[InstanceProcess<'_>],
        node: &str,
        cgroups: &mut CgroupCpu,
    ) -> Vec<CollectedMetric> {
        let mut metrics = Vec::new();
        for instance in instances {
            let Some(pid) = instance.pid else { continue };
            let app_label = format!("{}/{}", instance.namespace, instance.app);
            let measured = match instance.cgroup.and_then(|path| cgroups.read(path)) {
                Some(reading) => usage_metrics(pid, &app_label, &reading),
                None => self.collect_process_metrics(pid, &app_label),
            };
            for mut metric in measured {
                let labels = &mut metric.key.labels;
                labels.insert("namespace".to_string(), instance.namespace.to_string());
                labels.insert("instance".to_string(), instance.instance.to_string());
                labels.insert("node".to_string(), node.to_string());
                metrics.push(metric);
            }
        }
        cgroups.forget_unseen();
        metrics
    }

    /// Ask the agent which instances it runs and collect their per-process
    /// metrics (see [`Self::collect_instance_metrics`]).
    ///
    /// This is the per-app half of Bun's collection loop, kept here so the
    /// cluster tests drive the same code that feeds the autoscaler in
    /// production. Returns an empty vec when the agent doesn't answer.
    pub async fn collect_agent_instance_metrics(
        &self,
        agent: &tokio::sync::mpsc::Sender<crate::bun::agent::AgentCommand>,
        node: &str,
        cgroups: &mut CgroupCpu,
    ) -> Vec<CollectedMetric> {
        let (response, statuses) = tokio::sync::oneshot::channel();
        if agent
            .send(crate::bun::agent::AgentCommand::Status { response })
            .await
            .is_err()
        {
            return Vec::new();
        }
        let Ok(statuses) = statuses.await else {
            return Vec::new();
        };
        let paths: Vec<Option<PathBuf>> = statuses
            .iter()
            .map(|s| instance_cgroup(&s.namespace, &s.app_name, &s.id))
            .collect();
        let instances: Vec<InstanceProcess<'_>> = statuses
            .iter()
            .zip(&paths)
            .map(|(s, cgroup)| InstanceProcess {
                pid: s.pid,
                namespace: &s.namespace,
                app: &s.app_name,
                instance: &s.id,
                cgroup: cgroup.as_deref(),
            })
            .collect();
        let mut metrics = self.collect_instance_metrics(&instances, node, cgroups);
        metrics.extend(instance_restarts(&statuses, node));
        metrics
    }

    /// CPU (percent of one core) and resident memory of one process, or
    /// `None` when it isn't running. CPU is `None` until the collector has
    /// seen the process across two refreshes.
    pub fn process_usage(&self, pid: u32) -> Option<(Option<f64>, u64)> {
        let process = self.system.process(Pid::from_u32(pid))?;
        Some((Some(f64::from(process.cpu_usage())), process.memory()))
    }

    /// Collect per-process metrics for a given PID.
    ///
    /// Returns an empty vec if the process doesn't exist.
    pub fn collect_process_metrics(&self, pid: u32, app_label: &str) -> Vec<CollectedMetric> {
        let sysinfo_pid = Pid::from_u32(pid);
        let Some(process) = self.system.process(sysinfo_pid) else {
            return Vec::new();
        };

        let mut labels = BTreeMap::new();
        labels.insert("app".to_string(), app_label.to_string());
        labels.insert("pid".to_string(), pid.to_string());

        vec![
            CollectedMetric {
                key: MetricKey::with_labels("process_cpu_percent", labels.clone()),
                value: process.cpu_usage() as f64,
            },
            CollectedMetric {
                key: MetricKey::with_labels("process_memory_bytes", labels),
                value: process.memory() as f64,
            },
        ]
    }
}

/// How often each instance has restarted, as a counter with the labels of
/// [`SystemCollector::collect_instance_metrics`].
///
/// An instance waiting to start again has no process, and that's when its
/// count matters, so this doesn't skip one without a pid. A new instance
/// starts at zero, and so does one Bun adopts after its own restart.
fn instance_restarts(
    statuses: &[crate::bun::agent::InstanceStatus],
    node: &str,
) -> Vec<CollectedMetric> {
    statuses
        .iter()
        .map(|status| CollectedMetric {
            key: MetricKey::with_labels(
                INSTANCE_RESTARTS_METRIC,
                BTreeMap::from([
                    (
                        "app".to_string(),
                        format!("{}/{}", status.namespace, status.app_name),
                    ),
                    ("namespace".to_string(), status.namespace.clone()),
                    ("instance".to_string(), status.id.clone()),
                    ("node".to_string(), node.to_string()),
                ]),
            ),
            value: f64::from(status.restart_count),
        })
        .collect()
}

/// The cgroup Bun gives an app instance on Linux, or `None` elsewhere and
/// for an id that isn't an app instance's (a job attempt's, say).
fn instance_cgroup(namespace: &str, app: &str, instance: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    crate::grill::cgroup::instance_cgroup_path(
        namespace,
        app,
        &crate::grill::InstanceId(instance.to_string()),
    )
    .ok()
}

/// The per-instance samples from a cgroup's reading: CPU only once there is
/// one to give, and the throttling counters only when the group has the cpu
/// controller (#2847). The counters are stored raw; ratios are rates taken
/// at query time, so any window can be asked for.
fn usage_metrics(pid: u32, app_label: &str, reading: &CgroupReading) -> Vec<CollectedMetric> {
    let mut labels = BTreeMap::new();
    labels.insert("app".to_string(), app_label.to_string());
    labels.insert("pid".to_string(), pid.to_string());
    let sample = |name: &str, value: f64| CollectedMetric {
        key: MetricKey::with_labels(name, labels.clone()),
        value,
    };
    let mut metrics = Vec::new();
    if let Some(cpu) = reading.cpu_percent {
        metrics.push(sample("process_cpu_percent", cpu));
    }
    metrics.push(sample("process_memory_bytes", reading.memory_bytes as f64));
    if let Some(throttling) = reading.throttling {
        metrics.push(sample(CPU_PERIODS_METRIC, throttling.periods as f64));
        metrics.push(sample(
            CPU_THROTTLED_PERIODS_METRIC,
            throttling.throttled_periods as f64,
        ));
        metrics.push(sample(
            CPU_THROTTLED_SECONDS_METRIC,
            throttling.throttled_usec as f64 / 1e6,
        ));
    }
    metrics
}

impl Default for SystemCollector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    /// An instance in its restart backoff has no process, and still reports.
    #[test]
    fn a_crashed_instance_reports_its_restarts_without_a_pid() {
        let status = crate::bun::agent::InstanceStatus {
            id: "shop__web-0".into(),
            app_name: "web".into(),
            namespace: "shop".into(),
            state: "stopped".into(),
            restart_count: 3,
            host_port: None,
            exit_code: Some(1),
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
        };
        let metrics = super::instance_restarts(&[status], "n1");
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].value, 3.0);
        let labels = &metrics[0].key.labels;
        assert_eq!(labels["app"], "shop/web");
        assert_eq!(labels["instance"], "shop__web-0");
        assert_eq!(labels["node"], "n1");
    }

    /// The collection loop refreshed sysinfo on a runtime worker every
    /// tick: a read of several `/proc/<pid>` files for every process on the
    /// host, and a `statvfs` of every mount. A node running host jobs has
    /// thousands of processes. With the blocking pool held busy, a pending
    /// first poll means the refresh waits for a blocking thread rather than
    /// running inline (#1674).
    #[test]
    fn refreshing_runs_off_the_runtime() {
        let collector = super::SystemCollector::new();
        let collector =
            crate::off_runtime::assert_runs_on_blocking_pool(collector.refreshed()).unwrap();
        assert!(!collector.collect_node_metrics().is_empty());
    }

    #[test]
    fn exited_processes_are_forgotten_on_refresh() {
        let mut collector = SystemCollector::new();
        let mut children: Vec<_> = (0..20)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let pids: Vec<_> = children
            .iter()
            .map(|child| sysinfo::Pid::from_u32(child.id()))
            .collect();
        collector.refresh();
        assert!(
            pids.iter()
                .all(|pid| collector.system.process(*pid).is_some())
        );
        for child in &mut children {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        collector.refresh();
        let remembered: Vec<_> = pids
            .iter()
            .filter(|pid| collector.system.process(**pid).is_some())
            .collect();
        assert!(remembered.is_empty(), "still tracking {remembered:?}");
    }

    use super::*;

    #[test]
    fn collector_creates_without_panic() {
        let _collector = SystemCollector::new();
    }

    #[test]
    fn node_metrics_include_cpu() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_cpu_usage_percent")
        );
    }

    #[test]
    fn node_metrics_include_memory() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_memory_used_bytes")
        );
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_memory_total_bytes")
        );
    }

    #[test]
    fn node_metrics_include_disk() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_disk_used_bytes")
        );
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_disk_total_bytes")
        );
    }

    #[test]
    fn node_metrics_include_network() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_network_rx_bytes")
        );
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_network_tx_bytes")
        );
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_network_rx_packets")
        );
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "node_network_tx_packets")
        );
    }

    #[test]
    fn node_metrics_count() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        // cpu(1) + memory(2) + disk(2) + network(4) = 9
        assert_eq!(metrics.len(), 9);
    }

    #[test]
    fn node_metrics_follow_naming_convention() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        for m in &metrics {
            assert!(
                m.key.name.as_str().starts_with("node_"),
                "metric {} doesn't start with node_",
                m.key.name
            );
        }
    }

    #[test]
    fn memory_total_is_positive() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        let total = metrics
            .iter()
            .find(|m| m.key.name.as_str() == "node_memory_total_bytes")
            .unwrap();
        assert!(total.value > 0.0);
    }

    #[test]
    fn process_metrics_for_current_pid() {
        let collector = SystemCollector::new();
        let pid = std::process::id();
        let metrics = collector.collect_process_metrics(pid, "self");
        assert_eq!(metrics.len(), 2);
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "process_cpu_percent")
        );
        assert!(
            metrics
                .iter()
                .any(|m| m.key.name.as_str() == "process_memory_bytes")
        );
    }

    #[test]
    fn process_metrics_have_app_label() {
        let collector = SystemCollector::new();
        let pid = std::process::id();
        let metrics = collector.collect_process_metrics(pid, "myapp");
        for m in &metrics {
            assert_eq!(m.key.labels.get("app").unwrap(), "myapp");
        }
    }

    #[test]
    fn process_metrics_for_unknown_pid_returns_empty() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_process_metrics(999_999_999, "ghost");
        assert!(metrics.is_empty());
    }

    #[test]
    fn instance_metrics_label_namespace_slash_app() {
        // OBS3: the collection loop labels per-app metrics `namespace/app`.
        let collector = SystemCollector::new();
        let pid = std::process::id();
        let instances = [process(Some(pid), "web")];
        let metrics =
            collector.collect_instance_metrics(&instances, "node-a", &mut CgroupCpu::default());
        assert_eq!(metrics.len(), 2, "cpu + memory for the one live instance");
        for m in &metrics {
            assert_eq!(m.key.labels.get("app").unwrap(), "prod/web");
            assert_eq!(m.key.labels.get("namespace").unwrap(), "prod");
            assert_eq!(m.key.labels.get("instance").unwrap(), "web-0");
            assert_eq!(m.key.labels.get("node").unwrap(), "node-a");
        }
    }

    #[test]
    fn instance_metrics_skip_instances_without_a_pid() {
        let collector = SystemCollector::new();
        let pid = std::process::id();
        let instances = [
            process(None, "no-pid"),             // skipped
            process(Some(pid), "live"),          // collected
            process(Some(999_999_999), "ghost"), // no such process → empty
        ];
        let metrics =
            collector.collect_instance_metrics(&instances, "node-a", &mut CgroupCpu::default());
        // Only the live instance contributes (2 metrics).
        assert_eq!(metrics.len(), 2);
        assert!(
            metrics
                .iter()
                .all(|m| m.key.labels.get("app").unwrap() == "prod/live")
        );
    }

    #[test]
    fn instance_metrics_empty_input_is_empty() {
        let collector = SystemCollector::new();
        assert!(
            collector
                .collect_instance_metrics(&[], "node-a", &mut CgroupCpu::default())
                .is_empty()
        );
    }

    fn process(pid: Option<u32>, app: &str) -> InstanceProcess<'_> {
        InstanceProcess {
            pid,
            namespace: "prod",
            app,
            instance: "web-0",
            cgroup: None,
        }
    }

    fn value_of(metrics: &[CollectedMetric], name: &str) -> Option<f64> {
        metrics
            .iter()
            .find(|m| m.key.name.as_str() == name)
            .map(|m| m.value)
    }

    /// #2722: runc reports its `runc run` launcher as an instance's
    /// pid, and that process idles while the container works, so CPU
    /// autoscaling never saw a container busy. An instance with a cgroup is
    /// measured there: all of its processes, not the one the runtime names.
    #[test]
    fn instance_metrics_read_the_instance_cgroup_not_its_pid() {
        let cgroup = tempfile::tempdir().unwrap();
        std::fs::write(cgroup.path().join("memory.current"), "4096\n").unwrap();
        std::fs::write(
            cgroup.path().join("cpu.stat"),
            "usage_usec 1000\nuser_usec 900\n",
        )
        .unwrap();
        let collector = SystemCollector::new();
        let mut cgroups = CgroupCpu::default();
        let instance = InstanceProcess {
            cgroup: Some(cgroup.path()),
            ..process(Some(std::process::id()), "web")
        };

        // The first reading has no earlier one to take CPU from.
        let first = collector.collect_instance_metrics(&[instance], "node-a", &mut cgroups);
        assert_eq!(value_of(&first, "process_memory_bytes"), Some(4096.0));
        assert_eq!(value_of(&first, "process_cpu_percent"), None);

        // Ten CPU-seconds in well under ten seconds: over 100% of a core,
        // which this test's own idle process never reads.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(
            cgroup.path().join("cpu.stat"),
            "usage_usec 10001000\nuser_usec 900\n",
        )
        .unwrap();
        let second = collector.collect_instance_metrics(&[instance], "node-a", &mut cgroups);
        let cpu = value_of(&second, "process_cpu_percent").unwrap();
        assert!(cpu > 100.0, "cgroup CPU read as {cpu}%");
        for m in &second {
            assert_eq!(m.key.labels.get("app").unwrap(), "prod/web");
            assert_eq!(m.key.labels.get("instance").unwrap(), "web-0");
            assert_eq!(m.key.labels.get("node").unwrap(), "node-a");
        }
    }

    /// #2847: an instance whose cgroup has the cpu controller reports the
    /// three CFS bandwidth counters every tick, from its first reading on,
    /// with the same labels as its CPU and memory. Throttled time is stored
    /// in seconds, the Prometheus base unit.
    #[test]
    fn instance_metrics_store_the_cgroup_throttling_counters() {
        let cgroup = tempfile::tempdir().unwrap();
        std::fs::write(cgroup.path().join("memory.current"), "4096\n").unwrap();
        std::fs::write(
            cgroup.path().join("cpu.stat"),
            "usage_usec 1000\nnr_periods 200\nnr_throttled 50\nthrottled_usec 1500000\n",
        )
        .unwrap();
        let collector = SystemCollector::new();
        let instance = InstanceProcess {
            cgroup: Some(cgroup.path()),
            ..process(Some(std::process::id()), "web")
        };
        let metrics =
            collector.collect_instance_metrics(&[instance], "node-a", &mut CgroupCpu::default());
        assert_eq!(value_of(&metrics, CPU_PERIODS_METRIC), Some(200.0));
        assert_eq!(value_of(&metrics, CPU_THROTTLED_PERIODS_METRIC), Some(50.0));
        assert_eq!(value_of(&metrics, CPU_THROTTLED_SECONDS_METRIC), Some(1.5));
        for name in [
            CPU_PERIODS_METRIC,
            CPU_THROTTLED_PERIODS_METRIC,
            CPU_THROTTLED_SECONDS_METRIC,
        ] {
            let metric = metrics
                .iter()
                .find(|m| m.key.name.as_str() == name)
                .unwrap();
            let labels = &metric.key.labels;
            assert_eq!(labels.get("app").unwrap(), "prod/web");
            assert_eq!(labels.get("namespace").unwrap(), "prod");
            assert_eq!(labels.get("instance").unwrap(), "web-0");
            assert_eq!(labels.get("node").unwrap(), "node-a");
            assert_eq!(labels.get("pid").unwrap(), &std::process::id().to_string());
            assert!(
                crate::mayo::series::is_counter(name, &Default::default()),
                "{name} reads as a counter"
            );
        }
    }

    /// A cgroup without the cpu controller, or an instance with no cgroup
    /// at all (the process runtime, macOS), gives no throttling series.
    #[test]
    fn instance_metrics_without_throttling_counters_store_none() {
        let cgroup = tempfile::tempdir().unwrap();
        std::fs::write(cgroup.path().join("memory.current"), "4096\n").unwrap();
        std::fs::write(cgroup.path().join("cpu.stat"), "usage_usec 1000\n").unwrap();
        let collector = SystemCollector::new();
        let with_cgroup = InstanceProcess {
            cgroup: Some(cgroup.path()),
            ..process(Some(std::process::id()), "web")
        };
        let without = process(Some(std::process::id()), "other");
        let metrics = collector.collect_instance_metrics(
            &[with_cgroup, without],
            "node-a",
            &mut CgroupCpu::default(),
        );
        assert!(
            metrics.iter().all(
                |m| !m.key.name.as_str().starts_with("process_cpu_throttled")
                    && m.key.name.as_str() != CPU_PERIODS_METRIC
            ),
            "{:?}",
            metrics
                .iter()
                .map(|m| m.key.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// A cgroup that isn't there (a runtime that doesn't place instances in
    /// one, or a node without cgroup v2) falls back to the process.
    #[test]
    fn instance_metrics_fall_back_to_the_pid_without_a_cgroup() {
        let missing = tempfile::tempdir().unwrap();
        let gone = missing.path().join("gone");
        let collector = SystemCollector::new();
        let mut cgroups = CgroupCpu::default();
        let instance = InstanceProcess {
            cgroup: Some(gone.as_path()),
            ..process(Some(std::process::id()), "web")
        };
        let metrics = collector.collect_instance_metrics(&[instance], "node-a", &mut cgroups);
        assert_eq!(metrics.len(), 2, "cpu + memory from the process");
        assert!(value_of(&metrics, "process_memory_bytes").unwrap() > 4096.0);
    }

    #[test]
    fn process_metrics_follow_naming_convention() {
        let collector = SystemCollector::new();
        let pid = std::process::id();
        let metrics = collector.collect_process_metrics(pid, "test");
        for m in &metrics {
            assert!(
                m.key.name.as_str().starts_with("process_"),
                "metric {} doesn't start with process_",
                m.key.name
            );
        }
    }

    #[test]
    fn refresh_does_not_panic() {
        let mut collector = SystemCollector::new();
        collector.refresh();
        let metrics = collector.collect_node_metrics();
        assert!(!metrics.is_empty());
    }

    // -- Units pinned against the kernel, not against sysinfo --------------
    //
    // A sysinfo bump that changed bytes to KiB, or percent to a fraction,
    // would still pass every "metric exists and is positive" test above.
    // These compare with a figure read without sysinfo.

    fn metric_value(metrics: &[CollectedMetric], name: &str) -> f64 {
        metrics
            .iter()
            .find(|m| m.key.name.as_str() == name)
            .unwrap_or_else(|| panic!("no {name} metric"))
            .value
    }

    /// Installed RAM in bytes, as the kernel reports it.
    fn kernel_memory_total_bytes() -> u64 {
        #[cfg(target_os = "linux")]
        {
            let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap();
            let line = meminfo
                .lines()
                .find(|line| line.starts_with("MemTotal:"))
                .unwrap();
            let kib: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
            kib * 1024
        }
        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("/usr/sbin/sysctl")
                .args(["-n", "hw.memsize"])
                .output()
                .unwrap();
            String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        }
    }

    /// Resident set size of a process in bytes, from `ps` (which prints KiB).
    fn ps_resident_bytes(pid: u32) -> u64 {
        let output = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let kib: u64 = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        kib * 1024
    }

    #[test]
    fn node_memory_total_is_the_kernel_figure_in_bytes() {
        let collector = SystemCollector::new();
        let total = metric_value(&collector.collect_node_metrics(), "node_memory_total_bytes");
        assert_eq!(total as u64, kernel_memory_total_bytes());
    }

    #[test]
    fn node_memory_used_is_bytes_below_the_total() {
        let mut collector = SystemCollector::new();
        collector.refresh();
        let metrics = collector.collect_node_metrics();
        let used = metric_value(&metrics, "node_memory_used_bytes");
        let total = metric_value(&metrics, "node_memory_total_bytes");
        // Any running system uses more than 64 MiB; KiB would be far below.
        assert!(used > (64 << 20) as f64, "used {used} is not bytes");
        assert!(used <= total, "used {used} exceeds total {total}");
    }

    #[test]
    fn process_memory_is_resident_bytes_not_kibibytes() {
        let mut collector = SystemCollector::new();
        collector.refresh();
        let pid = std::process::id();
        let (_, memory) = collector.process_usage(pid).unwrap();
        let rss = ps_resident_bytes(pid);
        // The two reads are moments apart, so allow drift, but not the
        // factor of 1,024 a unit change would make.
        let ratio = memory as f64 / rss as f64;
        assert!(
            (0.5..2.0).contains(&ratio),
            "sysinfo says {memory} bytes, ps says {rss} bytes"
        );
    }

    #[test]
    fn process_cpu_is_percent_of_one_core_and_node_cpu_is_percent_of_all() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut collector = SystemCollector::new();
        collector.refresh();
        let stop = Arc::new(AtomicBool::new(false));
        let spinner = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut n: u64 = 0;
                while !stop.load(Ordering::Relaxed) {
                    n = std::hint::black_box(n.wrapping_add(1));
                }
            })
        };
        std::thread::sleep(std::time::Duration::from_secs(1));
        collector.refresh();
        stop.store(true, Ordering::Relaxed);
        spinner.join().unwrap();

        let (cpu, _) = collector.process_usage(std::process::id()).unwrap();
        let cpu = cpu.unwrap();
        // One busy thread is near 100 on a per-core scale. A 0..1 fraction
        // would stay at or below 1 even on an idle machine.
        assert!(cpu > 5.0, "process cpu {cpu} is not a percentage");

        let node = metric_value(&collector.collect_node_metrics(), "node_cpu_usage_percent");
        assert!(
            (0.0..=100.0).contains(&node),
            "node cpu {node} is not a 0-100 percentage"
        );
    }

    #[test]
    fn network_metrics_are_non_negative() {
        let collector = SystemCollector::new();
        let metrics = collector.collect_node_metrics();
        for m in metrics
            .iter()
            .filter(|m| m.key.name.as_str().contains("network"))
        {
            assert!(m.value >= 0.0, "{} is negative: {}", m.key.name, m.value);
        }
    }
}
