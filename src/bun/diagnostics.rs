//! Bounded, public telemetry used by `relish wtf`.
//!
//! The wire types deliberately omit certificate bodies, private material and
//! host filesystem paths. Collection can return degraded evidence alongside
//! the facts it did observe, rather than hiding a partial failure.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sysinfo::Disks;

use crate::bun::agent::InstanceStatus;
use crate::config::Replicas;

const MAX_DIAGNOSTIC_INSTANCES: usize = 4096;

/// One diagnostic source and its collection status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DiagnosticSource<T> {
    /// Every required fact was observed.
    Available {
        /// Unix timestamp, in seconds, when collection completed.
        observed_at: u64,
        /// Collected value.
        value: T,
    },
    /// Some facts were observed but the inventory is incomplete.
    Degraded {
        /// Unix timestamp, in seconds, when collection completed.
        observed_at: u64,
        /// Facts which were still safe to use.
        value: T,
        /// Why the source is incomplete.
        reason: String,
    },
    /// The source should have worked but could not be read.
    Unavailable {
        /// Concrete collection failure.
        reason: String,
    },
    /// This runtime or configuration cannot expose the fact.
    Unsupported {
        /// Missing capability or telemetry contract.
        reason: String,
    },
}

impl<T> DiagnosticSource<T> {
    /// Borrow all usable evidence, including evidence from a degraded source.
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Available { value, .. } | Self::Degraded { value, .. } => Some(value),
            Self::Unavailable { .. } | Self::Unsupported { .. } => None,
        }
    }
}

/// A configured storage domain. The path remains server-side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticStoragePath {
    /// Stable storage-domain name.
    pub domain: String,
    /// Configured filesystem path.
    pub path: PathBuf,
}

/// Startup facts needed only by the local diagnostics endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagnosticStaticEvidence {
    /// Configured data, image, log, metric and volume paths.
    pub storage_paths: Vec<DiagnosticStoragePath>,
    /// Public node leaf metadata, when cluster mTLS is configured.
    pub node_certificate: Option<PublicCertificateMetadata>,
    /// The stores whose export is failing, as Bun's disk-pressure task
    /// last found them.
    pub export_holds: ExportHolds,
    /// The node's image store: unpacked sizes and how its last collection
    /// pass went (#2524). Unset on a node whose runtime pulls no images.
    pub image_store: crate::grill::image::ImageStoreStatus,
    /// Whether the node's snapshot schedule uploads archives
    /// (`[storage.snapshots]` with an interval and an `upload_url`).
    pub archives_volumes: bool,
}

/// A store whose export is failing (#2062). With an export destination set,
/// Bun prunes only what it has exported, so while the export fails it
/// prunes nothing: the store's size cap and retention are both on hold.
///
/// No error text: an object store's error can name a host path, and this
/// payload never carries one. Bun's log has the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportHoldEvidence {
    /// `logs` or `metrics`.
    pub storage_domain: String,
    /// Unix seconds of the first failed export since the last one that
    /// worked.
    pub failing_since: u64,
}

/// Which stores' exports are failing, shared between the disk-pressure task
/// that finds out and the diagnostics endpoint that reports it.
///
/// A std mutex: it's held only to update or copy a small map, in
/// synchronous code, never across an `.await`.
#[derive(Debug, Clone, Default)]
pub struct ExportHolds(std::sync::Arc<std::sync::Mutex<BTreeMap<String, u64>>>);

// Two handles are equal when they share one record. Needed because
// `StaticCapabilities` compares equal by value; nothing compares holds.
impl PartialEq for ExportHolds {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ExportHolds {}

impl ExportHolds {
    /// Record the outcome of one export attempt for `storage_domain`: a
    /// failure starts (or continues) a hold, anything else ends it.
    pub fn record(&self, storage_domain: &str, failed: bool, now: u64) {
        let mut holds = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if failed {
            holds.entry(storage_domain.to_string()).or_insert(now);
        } else {
            holds.remove(storage_domain);
        }
    }

    /// The holds in force, sorted by storage domain.
    pub fn current(&self) -> Vec<ExportHoldEvidence> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(storage_domain, failing_since)| ExportHoldEvidence {
                storage_domain: storage_domain.clone(),
                failing_since: *failing_since,
            })
            .collect()
    }
}

/// A node's image collection that keeps failing or being refused, so its
/// unpacked images aren't being removed (#2524). No error text: it could
/// name a host path, and this payload never carries one. Bun's log has the
/// reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageCollectionEvidence {
    /// What went wrong with the last pass.
    pub problem: crate::grill::image::CollectionProblem,
    /// Unix seconds of the first pass with this problem since one worked.
    pub since: u64,
    /// Bytes the node's unpacked images take, as their markers record.
    pub unpacked_bytes: u64,
}

/// A node whose move fence keeps its placement reconciler from acting on
/// the leader's answers (#3099 review F1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveFenceEvidence {
    /// What's wrong.
    pub problem: crate::moves::fence::FenceProblem,
    /// Unix seconds since when.
    pub since: u64,
}

/// Capacity evidence for one configured storage domain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskUsageEvidence {
    /// Node-local filesystem identity. Absent on older or unsupported reporters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_id: Option<String>,
    /// Stable domain such as `images`, `logs` or `volumes`.
    pub storage_domain: String,
    /// Bytes used on the filesystem containing that domain.
    pub used_bytes: u64,
    /// Total bytes on that filesystem.
    pub total_bytes: u64,
    /// Derived percentage, retained so clients use one calculation.
    pub used_percent: f64,
}

/// One instance's CPU throttling over a window of the node's stored
/// metrics (#2847): the increase of its cgroup `cpu.stat` counters, as the
/// metrics collector recorded them every tick. Read from history, so a
/// peak that ended before `relish wtf` ran still shows. The same increase
/// minute by minute lets `relish wtf` judge a recent rate and how long it
/// has held (#2880).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuThrottleEvidence {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Instance identifier.
    pub instance: String,
    /// Increase in `nr_periods`: CFS periods in which it ran.
    pub periods: u64,
    /// Increase in `nr_throttled`: periods in which it ran out of quota.
    pub throttled_periods: u64,
    /// Increase in `throttled_usec`, in seconds summed over CPUs.
    pub throttled_seconds: f64,
    /// Width of the window read.
    pub window_seconds: u64,
    /// The CPU limit in its cgroup's `cpu.max`, in millicores; `None`
    /// when it has none or the instance has gone.
    pub cpu_limit_millicores: Option<u64>,
    /// The same increases, minute by minute, oldest first (#2880). A
    /// minute with no samples is left out.
    pub minutes: Vec<CpuThrottleMinute>,
}

/// One minute of an instance's CPU throttling counters (#2880): the rise
/// that the samples taken in that minute add. Minutes start on whole
/// multiples of 60 s of Unix time, so `relish wtf` can add up an app's
/// instances on every node minute by minute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuThrottleMinute {
    /// Unix timestamp, in seconds, the minute starts at.
    pub minute: u64,
    /// Increase in `nr_periods` that minute.
    pub periods: u64,
    /// Increase in `nr_throttled` that minute.
    pub throttled_periods: u64,
    /// Increase in `throttled_usec` that minute, in seconds.
    pub throttled_seconds: f64,
}

/// One instance's latency histogram over a window of its stored history,
/// minute by minute (#2849): how much each bucket grew in the samples
/// taken that minute. A minute's `+Inf` bucket is its request count, so
/// `relish wtf` can relate the app's latency to its load after adding up
/// its instances on every node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyEvidence {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Instance identifier.
    pub instance: String,
    /// The histogram read, by its base name
    /// ([`crate::mayo::series::pick_latency_histogram`]).
    pub metric: String,
    /// The buckets' upper bounds as their `le` labels, lowest first, `+Inf`
    /// last. JSON has no infinity, so the bounds travel as text.
    pub bounds: Vec<String>,
    /// Minutes with samples, oldest first.
    pub minutes: Vec<LatencyMinute>,
}

/// One minute of an instance's latency histogram (#2849). Minutes start
/// on whole multiples of 60 s of Unix time, like [`CpuThrottleMinute`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyMinute {
    /// Unix timestamp, in seconds, the minute starts at.
    pub minute: u64,
    /// Each bucket's increase that minute, in the order of
    /// [`LatencyEvidence::bounds`].
    pub counts: Vec<f64>,
}

/// An instance's latency minutes, `bounds` and all, back as
/// [`crate::mayo::load::LoadMinute`]s. A bound that isn't a number is
/// skipped with its counts.
pub fn load_minutes(
    bounds: &[String],
    minutes: &[LatencyMinute],
) -> Vec<crate::mayo::load::LoadMinute> {
    let bounds: Vec<Option<f64>> = bounds
        .iter()
        .map(|le| crate::mayo::series::parse_bound(le))
        .collect();
    minutes
        .iter()
        .map(|minute| crate::mayo::load::LoadMinute {
            minute: minute.minute,
            buckets: bounds
                .iter()
                .zip(&minute.counts)
                .filter_map(|(bound, count)| {
                    Some(crate::mayo::series::Bucket {
                        upper_bound: (*bound)?,
                        count: *count,
                    })
                })
                .collect(),
        })
        .collect()
}

/// A bucket bound as its `le` label: `+Inf` for infinity.
fn bound_label(bound: f64) -> String {
    if bound.is_infinite() {
        "+Inf".to_string()
    } else {
        bound.to_string()
    }
}

/// One app's latency histogram on a node, from its stored `_bucket` rows:
/// the histogram picked for the app and each instance's bucket increases
/// (#2849).
#[derive(Debug, Clone)]
pub(crate) struct AppLatencyHistogram {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// The histogram read, by its base name
    /// ([`crate::mayo::series::pick_latency_histogram`]).
    pub metric: String,
    /// Each instance's bucket increases per scrape interval.
    pub instances: Vec<crate::mayo::series::InstanceHistogram>,
}

/// Each app's latency histogram from stored `(timestamp, name, labels
/// JSON, value)` rows of `_bucket` series (#2849). Rows are grouped by
/// app, and each app's latency histogram is picked from the ones it has.
/// Rows without an app, namespace and instance label (the node's own
/// histograms) are skipped. `/v1/diagnostics` and `relish top` both read
/// latency this way.
pub(crate) fn app_latency_histograms(
    rows: &[(u64, String, String, f64)],
) -> Vec<AppLatencyHistogram> {
    use crate::mayo::rollup::MetricsQueryRow;
    use crate::mayo::series;
    type AppKey = (String, String);
    let mut apps: BTreeMap<AppKey, BTreeMap<&str, Vec<MetricsQueryRow>>> = BTreeMap::new();
    for (timestamp, name, labels, value) in rows {
        let Some(base) = name.strip_suffix("_bucket") else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<BTreeMap<String, String>>(labels) else {
            continue;
        };
        let (Some(app_label), Some(namespace), Some(_)) = (
            parsed.get("app"),
            parsed.get("namespace"),
            parsed.get(series::INSTANCE_LABEL),
        ) else {
            continue;
        };
        // The collector labels an instance's app `namespace/app`.
        let app = app_label
            .strip_prefix(&format!("{namespace}/"))
            .unwrap_or(app_label);
        apps.entry((app.to_string(), namespace.clone()))
            .or_default()
            .entry(base)
            .or_default()
            .push(MetricsQueryRow {
                timestamp: *timestamp,
                metric_name: name.clone(),
                labels: labels.clone(),
                value: *value,
            });
    }
    apps.into_iter()
        .filter_map(|((app, namespace), histograms)| {
            let metric = series::pick_latency_histogram(histograms.keys().copied())?;
            Some(AppLatencyHistogram {
                instances: series::bucket_increases(&histograms[metric]),
                metric: metric.to_string(),
                app,
                namespace,
            })
        })
        .collect()
}

/// Each instance's latency histogram over the window, minute by minute,
/// from the stored rows of `_bucket` series (#2849): each app's latency
/// histogram ([`app_latency_histograms`]) with each instance's bucket
/// increases cut into whole minutes. Pure, so the tests run it over rows.
pub(crate) fn latency_history(rows: &[(u64, String, String, f64)]) -> Vec<LatencyEvidence> {
    let mut evidence = Vec::new();
    for app in app_latency_histograms(rows) {
        for histogram in app.instances {
            let minutes = crate::mayo::load::instance_minutes(&histogram);
            let mut bounds: Vec<f64> = minutes
                .iter()
                .flat_map(|minute| minute.buckets.iter().map(|bucket| bucket.upper_bound))
                .collect();
            bounds.sort_by(f64::total_cmp);
            bounds.dedup();
            let minutes = minutes
                .iter()
                .map(|minute| LatencyMinute {
                    minute: minute.minute,
                    counts: bounds
                        .iter()
                        .map(|bound| {
                            minute
                                .buckets
                                .iter()
                                .find(|bucket| bucket.upper_bound == *bound)
                                .map_or(0.0, |bucket| bucket.count)
                        })
                        .collect(),
                })
                .collect();
            evidence.push(LatencyEvidence {
                app: app.app.clone(),
                namespace: app.namespace.clone(),
                instance: histogram.instance,
                metric: app.metric.clone(),
                bounds: bounds.into_iter().map(bound_label).collect(),
                minutes,
            });
        }
    }
    evidence
}

/// The `latency` a node that doesn't report it is read as.
fn latency_not_reported() -> DiagnosticSource<Vec<LatencyEvidence>> {
    DiagnosticSource::Unsupported {
        reason: "this node doesn't report latency".to_string(),
    }
}

/// Certificate metadata safe to return from an authenticated read endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicCertificateMetadata {
    /// `node` or `workload`.
    pub certificate_kind: String,
    /// Node name or SPIFFE URI.
    pub identity: String,
    /// X.509 issuer distinguished name.
    pub issuer: String,
    /// X.509 serial number in hexadecimal.
    pub serial: String,
    /// Unix timestamp, in seconds, when the leaf expires.
    pub not_after: u64,
    /// Current lifecycle state such as `valid`, `grace_period` or
    /// `restart_required`.
    pub rotation_state: String,
    /// Whether Bun can rotate this leaf without a process restart.
    pub automatic_rotation: bool,
}

/// Complete local payload for the authenticated diagnostics API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalDiagnosticSnapshot {
    /// Wire schema version.
    pub schema_version: u32,
    /// Node which made the observations.
    pub node_id: String,
    /// Unix timestamp, in seconds, when collection completed.
    pub observed_at: u64,
    /// Per-storage-domain capacity.
    pub disks: DiagnosticSource<Vec<DiskUsageEvidence>>,
    /// Each instance's CPU throttling over the window, from stored metrics.
    pub cpu_throttling: DiagnosticSource<Vec<CpuThrottleEvidence>>,
    /// Each instance's latency histogram over the window, minute by
    /// minute, from stored metrics (#2849).
    #[serde(default = "latency_not_reported")]
    pub latency: DiagnosticSource<Vec<LatencyEvidence>>,
    /// Public certificate lifecycle metadata.
    pub certificates: DiagnosticSource<Vec<PublicCertificateMetadata>>,
    /// This node's council backup loop (#2016); unsupported on a standalone
    /// node, which has no council.
    pub backup: DiagnosticSource<crate::council::backup::BackupStatus>,
    /// Stores whose export is failing, so their retention is on hold.
    #[serde(default)]
    pub export_holds: Vec<ExportHoldEvidence>,
    /// The node's image collection, when its last pass failed or was
    /// refused (#2524).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_collection: Option<ImageCollectionEvidence>,
    /// The node's move fence, when it keeps the placement reconciler from
    /// acting (#3099 review F1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_fence: Option<MoveFenceEvidence>,
    /// Whether the node's snapshot schedule uploads archives of its volumes
    /// to an object store (#2114): a volume app with no standby on a node
    /// that doesn't is lost with the node.
    pub archives_volumes: bool,
}

/// Desired service state used to distinguish an intentionally empty service
/// from a service which lost all of its backends.
///
/// A node of a later release may answer with fields this one doesn't know,
/// and `relish` and the other nodes still have to read the rest: nothing here
/// or beneath may refuse an unknown field. A field never changes its meaning
/// under the same name; a new one only adds to what's here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredAppEvidence {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Desired replicas after resolving fixed versus daemon mode, or the
    /// autoscaler's count once it has scaled the app (#2895).
    pub desired_replicas: u32,
    /// Placements currently recorded by the scheduler.
    pub scheduled_replicas: u32,
    /// Those placements per node. Empty on a standalone node.
    #[serde(default)]
    pub placements: BTreeMap<String, u32>,
    /// Declared service port. `None` means this app is not a service.
    pub service_port: Option<u16>,
    /// Why the scheduler won't place the app: its namespace quota has no
    /// room. `None` when nothing blocks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<crate::reported::Reported<crate::meat::quota::QuotaError>>,
    /// What's wrong with a node that holds this app's managed volume, as the
    /// leader's last scheduling pass found it (#3485). The scheduler waits
    /// for that node rather than start the app elsewhere on an empty volume
    /// (#423). It has no default: an answer without it must not read as
    /// "nothing is wrong".
    pub volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem,
    /// The nodes a council recovery holds the app on (#3309): each starts
    /// it only on a volume it already has, so a home that came back on an
    /// empty disk leaves it unstarted until the operator restores it, or
    /// stops and applies it to start it empty. Empty when it isn't held,
    /// and for a stopped app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_held_on: Vec<String>,
    /// The scheduler placed only some of the app's replicas: how many, out
    /// of how many, and why the rest have no node (#702). `None` when every
    /// replica is placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unschedulable: Option<ReportedShortfall>,
    /// The nodes that hold this app's managed volumes, live or not: where
    /// each replica is placed, or when it isn't (a stopped app, a replica a
    /// forced drain holds stopped), where it last ran. Snapshot requests go there, whichever node receives them
    /// (#482). Empty for an app without a managed volume.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_homes: Vec<String>,
    /// The container mount paths of the managed volumes the app's spec
    /// declares. A volume on a node that no app declares any more is one
    /// `relish volumes delete` may remove (#2121).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_volumes: Vec<String>,
    /// `relish stop` holds the app at no replicas until it's applied again.
    /// It keeps its volumes to start on, but removing one is allowed: the
    /// app then starts on an empty volume (#2121).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// The nodes whose copy of the app's managed volumes a cold move holds
    /// (#657): the source and the target of every move in flight, and of
    /// one that needs recovery. Neither copy may be removed while it does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moving_copies: Vec<String>,
    /// The nodes where a forced drain (`relish drain --force`) holds one of
    /// the app's replicas stopped on the data in its managed volumes. Such
    /// a node takes one last snapshot of them, as after a `relish stop`
    /// (#3367). `volume_homes` names it too, as a home like any other.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub force_stopped_on: Vec<String>,
    /// The app's current spec failed to roll out on a node (#692): the
    /// leader holds every other node on the previous spec until a different
    /// spec is applied. `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_failed: Option<crate::meat::deploy_types::RolloutFailure>,
    /// Steps of the app's rollout held by nodes that are out of the
    /// cluster (#3082). Each holds part of the rollout's budget until the
    /// node comes back or leaves the placement, so the rest of the
    /// rollout waits. Empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollout_waiting_on: Vec<crate::cluster::rollout::RolloutWait>,
    /// The app's replicas on draining nodes whose replacements no other
    /// node can take (#3218), with the scheduler's reason. They keep
    /// running where they are, so the app's shortfall is its replacements,
    /// not the app (#3238). Empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drain_waiting: Vec<crate::cluster::drain::WaitingWorkload>,
    /// The token that manages the app, when a controller owns it (#1125).
    /// A controller reads this to find the apps it claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The app's CPU autoscaler, when the leader runs one for it (#2880).
    /// `None` without an `[autoscale]` on `cpu`, and on a standalone node,
    /// which runs no autoscaler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_autoscale: Option<CpuAutoscaleEvidence>,
    /// The app's standby copy (#2114): its node, where it stands and how
    /// old its copy is. `None` for an app without `[standby]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby: Option<crate::standby::evidence::StandbyEvidence>,
    /// The app's last recovery rehearsal (#632), as a reader should see
    /// it. `None` when it was never rehearsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rehearsal: Option<crate::rehearsal::LastRehearsal>,
}

/// An app the scheduler placed only part of, as an answer has it (#702).
///
/// The council's [`Unschedulable`](crate::meat::types::Unschedulable) has the
/// same fields, and the same JSON today. It's a type of its own because the
/// two read differently: the council refuses what it doesn't know, while an
/// answer ignores a new field and keeps a reason it can't read (#3485).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedShortfall {
    /// Replicas placed.
    pub placed: u32,
    /// Replicas wanted.
    pub wanted: u32,
    /// Why the rest have no node.
    pub reason: crate::reported::Reported<crate::meat::types::UnplacedReason>,
}

impl From<crate::meat::types::Unschedulable> for ReportedShortfall {
    fn from(short: crate::meat::types::Unschedulable) -> Self {
        Self {
            placed: short.placed,
            wanted: short.wanted,
            reason: short.reason.into(),
        }
    }
}

impl std::fmt::Display for ReportedShortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "placed {} of {} replicas: {}",
            self.placed, self.wanted, self.reason
        )
    }
}

/// An app's CPU autoscaler (#2880): how many replicas it wants now and the
/// most it may add. Below `max`, the autoscaler answers CPU pressure by
/// adding replicas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuAutoscaleEvidence {
    /// Replicas it wants now: its override, or the spec's count before it
    /// has scaled.
    pub replicas: u32,
    /// `[autoscale] max`.
    pub max: u32,
}

impl CpuAutoscaleEvidence {
    /// The CPU autoscaler of `spec`, when it has one, given the override
    /// the autoscaler last wrote for it.
    pub fn for_spec(
        spec: &crate::config::app::AppSpec,
        override_replicas: Option<u32>,
    ) -> Option<Self> {
        let autoscale = spec.autoscale.as_ref()?;
        let metric = crate::meat::autoscaler::AutoscaleMetric::parse(&autoscale.metric).ok()?;
        if metric != crate::meat::autoscaler::AutoscaleMetric::Cpu {
            return None;
        }
        let Replicas::Fixed(spec_replicas) = spec.replicas else {
            return None;
        };
        Some(Self {
            replicas: override_replicas.unwrap_or(spec_replicas),
            max: autoscale.max,
        })
    }
}

/// Whether one app's current spec has finished rolling out, as the leader
/// sees it (`GET /v1/diagnostics/rollouts`, #2240).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutEvidence {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// [`crate::meat::deploy_types::rollout_fingerprint`] of the app's
    /// current spec.
    pub fingerprint: String,
    /// The current spec runs healthy on every node it's placed on, and the
    /// leader has recorded it as released. `false` while a changed spec
    /// still rolls out, and before a new app's first rollout finishes.
    pub rolled_out: bool,
}

/// How far back `/v1/diagnostics` reads each instance's stored CPU
/// throttling by default: twenty minutes (#2880). `relish wtf` judges a
/// five-minute rate and needs it to have held for fifteen, so the oldest
/// rate it reads starts twenty minutes ago.
pub const CPU_THROTTLE_WINDOW_SECONDS: u64 = 1200;

/// Current diagnostics wire schema.
pub const LOCAL_DIAGNOSTIC_SCHEMA_VERSION: u32 = 4;

/// Resolve a fixed or daemon-set replica declaration for current membership.
pub fn desired_replica_count(replicas: Replicas, live_nodes: usize) -> u32 {
    match replicas {
        Replicas::Fixed(count) => count,
        Replicas::DaemonSet => u32::try_from(live_nodes.max(1)).unwrap_or(u32::MAX),
    }
}

/// Extract safe public metadata from a DER certificate.
pub fn public_certificate_metadata(
    certificate_kind: &str,
    identity: &str,
    certificate_der: &[u8],
    rotation_state: &str,
    automatic_rotation: bool,
) -> Result<PublicCertificateMetadata, String> {
    let (_, certificate) = x509_parser::parse_x509_certificate(certificate_der)
        .map_err(|error| format!("could not parse {certificate_kind} certificate: {error}"))?;
    let not_after = certificate.validity().not_after.timestamp();
    let not_after = u64::try_from(not_after)
        .map_err(|_| format!("{certificate_kind} certificate expires before Unix epoch"))?;
    Ok(PublicCertificateMetadata {
        certificate_kind: certificate_kind.to_string(),
        identity: identity.to_string(),
        issuer: certificate.issuer().to_string(),
        serial: certificate.raw_serial_as_string(),
        not_after,
        rotation_state: rotation_state.to_string(),
        automatic_rotation,
    })
}

/// Collect attributed capacity for configured storage paths.
pub fn collect_disk_usage(
    storage_paths: &[DiagnosticStoragePath],
    observed_at: u64,
) -> DiagnosticSource<Vec<DiskUsageEvidence>> {
    if storage_paths.is_empty() {
        return DiagnosticSource::Unsupported {
            reason: "configured storage paths were not supplied to diagnostics".to_string(),
        };
    }
    let disks = Disks::new_with_refreshed_list();
    let mounts = disks
        .list()
        .iter()
        .map(|disk| MountCapacity {
            filesystem_id: filesystem_identity(disk.mount_point()),
            mount: disk.mount_point().to_path_buf(),
            total_bytes: disk.total_space(),
            available_bytes: disk.available_space(),
        })
        .collect::<Vec<_>>();
    disk_usage_from_mounts(storage_paths, &mounts, observed_at)
}

#[cfg(unix)]
fn filesystem_identity(mount: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(mount)
        .ok()
        .map(|metadata| format!("device:{:x}", metadata.dev()))
}

#[cfg(not(unix))]
fn filesystem_identity(_mount: &std::path::Path) -> Option<String> {
    None
}

#[derive(Debug, Clone)]
struct MountCapacity {
    filesystem_id: Option<String>,
    mount: PathBuf,
    total_bytes: u64,
    available_bytes: u64,
}

fn disk_usage_from_mounts(
    storage_paths: &[DiagnosticStoragePath],
    mounts: &[MountCapacity],
    observed_at: u64,
) -> DiagnosticSource<Vec<DiskUsageEvidence>> {
    if mounts.is_empty() {
        return DiagnosticSource::Unavailable {
            reason: "the operating system returned no mounted disks".to_string(),
        };
    }
    let mut values = Vec::new();
    let mut errors = Vec::new();
    for storage in storage_paths {
        let mount = mounts
            .iter()
            .filter(|mount| storage.path.starts_with(&mount.mount))
            .max_by_key(|mount| mount.mount.components().count());
        let Some(mount) = mount else {
            errors.push(format!(
                "no mounted filesystem contains the {} storage domain",
                storage.domain
            ));
            continue;
        };
        if mount.total_bytes == 0 || mount.available_bytes > mount.total_bytes {
            errors.push(format!(
                "invalid capacity returned for the {} storage domain",
                storage.domain
            ));
            continue;
        }
        let used_bytes = mount.total_bytes - mount.available_bytes;
        values.push(DiskUsageEvidence {
            filesystem_id: mount.filesystem_id.clone(),
            storage_domain: storage.domain.clone(),
            used_bytes,
            total_bytes: mount.total_bytes,
            used_percent: used_bytes as f64 * 100.0 / mount.total_bytes as f64,
        });
    }
    values.sort_by(|left, right| left.storage_domain.cmp(&right.storage_domain));
    finish_collection(values, errors, observed_at)
}

/// The CPU limits of `instances`, in millicores, from each cgroup's
/// `cpu.max`. An instance with no limit, no cgroup or an unreadable file
/// is left out: the limit only explains a throttling finding.
pub(crate) async fn read_cpu_limits(instances: &[InstanceStatus]) -> BTreeMap<String, u64> {
    let reads = instances
        .iter()
        .filter(|instance| instance.pid.is_some())
        .take(MAX_DIAGNOSTIC_INSTANCES)
        .map(|instance| async move {
            let path = crate::grill::cgroup::instance_cgroup_path(
                &instance.namespace,
                &instance.app_name,
                &crate::grill::InstanceId(instance.id.clone()),
            )
            .ok()?
            .join("cpu.max");
            let contents = tokio::fs::read_to_string(&path).await.ok()?;
            Some((instance.id.clone(), parse_cpu_max(&contents)?))
        });
    futures_util::future::join_all(reads)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// `evidence` without the apps that have no instance on this node now,
/// given `present` as `(namespace, app)` pairs (#3369). The metrics store
/// keeps a deleted app's counters for the whole lookback, and a throttling
/// finding mustn't name an app that's gone. An app still here keeps every
/// instance's history, a replaced instance's too, so an episode survives a
/// restart.
pub(crate) fn drop_departed_apps(
    evidence: Vec<CpuThrottleEvidence>,
    present: &BTreeSet<(String, String)>,
) -> Vec<CpuThrottleEvidence> {
    evidence
        .into_iter()
        .filter(|item| present.contains(&(item.namespace.clone(), item.app.clone())))
        .collect()
}

/// A cgroup v2 `cpu.max` (`QUOTA PERIOD`, both in microseconds) as
/// millicores, or `None` for `max`, which is no limit.
fn parse_cpu_max(contents: &str) -> Option<u64> {
    let mut fields = contents.split_ascii_whitespace();
    let quota = fields.next()?.parse::<u64>().ok()?;
    let period = fields.next()?.parse::<u64>().ok()?;
    if period == 0 {
        return None;
    }
    Some(quota * 1000 / period)
}

/// One series' rises between consecutive samples, each at the later
/// sample's timestamp. A counter that reset (its instance restarted under
/// the same labels) counts from zero, so it doesn't count backwards.
fn rises(points: &mut [(u64, f64)]) -> Vec<(u64, f64)> {
    points.sort_by_key(|(timestamp, _)| *timestamp);
    points
        .windows(2)
        .map(|pair| {
            let (before, after) = (pair[0].1, pair[1].1);
            let rise = if after >= before {
                after - before
            } else {
                after
            };
            (pair[1].0, rise)
        })
        .collect()
}

/// Each instance's CPU throttling over `window_seconds`, from the stored
/// `(timestamp, name, labels JSON, value)` rows of the three throttling
/// counters (#2847). Every series (one per label set: a restart gets a new
/// PID label) adds its rise, in total and to the minute each sample was
/// taken in (#2880); `limits` adds each instance's CPU limit. Pure, so the
/// tests run it over rows.
pub(crate) fn cpu_throttle_history(
    rows: &[(u64, String, String, f64)],
    window_seconds: u64,
    limits: &BTreeMap<String, u64>,
) -> Vec<CpuThrottleEvidence> {
    use crate::mayo::collector::{
        CPU_PERIODS_METRIC, CPU_THROTTLED_PERIODS_METRIC, CPU_THROTTLED_SECONDS_METRIC,
    };
    // Each series' points, keyed by metric name and labels.
    let mut series: BTreeMap<(&str, &str), Vec<(u64, f64)>> = BTreeMap::new();
    for (timestamp, name, labels, value) in rows {
        series
            .entry((name.as_str(), labels.as_str()))
            .or_default()
            .push((*timestamp, *value));
    }
    let mut instances: BTreeMap<String, CpuThrottleEvidence> = BTreeMap::new();
    let mut minutes: BTreeMap<String, BTreeMap<u64, CpuThrottleMinute>> = BTreeMap::new();
    for ((name, labels), mut points) in series {
        let Ok(labels) = serde_json::from_str::<BTreeMap<String, String>>(labels) else {
            continue;
        };
        let (Some(app_label), Some(namespace), Some(instance)) = (
            labels.get("app"),
            labels.get("namespace"),
            labels.get("instance"),
        ) else {
            continue;
        };
        // The collector labels an instance's app `namespace/app`.
        let app = app_label
            .strip_prefix(&format!("{namespace}/"))
            .unwrap_or(app_label);
        let rises = rises(&mut points);
        let instance_minutes = minutes.entry(instance.clone()).or_default();
        for (timestamp, rise) in &rises {
            let minute = timestamp - timestamp % 60;
            let bucket = instance_minutes
                .entry(minute)
                .or_insert_with(|| CpuThrottleMinute {
                    minute,
                    periods: 0,
                    throttled_periods: 0,
                    throttled_seconds: 0.0,
                });
            match name {
                CPU_PERIODS_METRIC => bucket.periods += *rise as u64,
                CPU_THROTTLED_PERIODS_METRIC => bucket.throttled_periods += *rise as u64,
                CPU_THROTTLED_SECONDS_METRIC => bucket.throttled_seconds += rise,
                _ => {}
            }
        }
        let rise: f64 = rises.iter().map(|(_, rise)| rise).sum();
        let evidence = instances
            .entry(instance.clone())
            .or_insert_with(|| CpuThrottleEvidence {
                app: app.to_string(),
                namespace: namespace.clone(),
                instance: instance.clone(),
                periods: 0,
                throttled_periods: 0,
                throttled_seconds: 0.0,
                window_seconds,
                cpu_limit_millicores: limits.get(instance).copied(),
                minutes: Vec::new(),
            });
        match name {
            CPU_PERIODS_METRIC => evidence.periods += rise as u64,
            CPU_THROTTLED_PERIODS_METRIC => evidence.throttled_periods += rise as u64,
            CPU_THROTTLED_SECONDS_METRIC => evidence.throttled_seconds += rise,
            _ => {}
        }
    }
    for (instance, evidence) in &mut instances {
        if let Some(instance_minutes) = minutes.remove(instance) {
            evidence.minutes = instance_minutes.into_values().collect();
        }
    }
    instances.into_values().collect()
}

fn finish_collection<T>(
    values: Vec<T>,
    errors: Vec<String>,
    observed_at: u64,
) -> DiagnosticSource<Vec<T>> {
    if errors.is_empty() {
        DiagnosticSource::Available {
            observed_at,
            value: values,
        }
    } else if values.is_empty() {
        DiagnosticSource::Unavailable {
            reason: errors.join("; "),
        }
    } else {
        DiagnosticSource::Degraded {
            observed_at,
            value: values,
            reason: errors.join("; "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reported::Reported;

    /// A row with every part of the answer filled in.
    fn full_app_row() -> serde_json::Value {
        serde_json::json!({
            "app": "db", "namespace": "prod", "desired_replicas": 2, "scheduled_replicas": 1,
            "placements": {"node-1": 1}, "service_port": 5432,
            "blocked": {"MaxAppsExceeded": {"namespace": "prod", "current": 3, "limit": 3}},
            "volume_home_problem": {
                "status": "problem", "replica": 1, "node": "node-2", "code": "labels_unheard",
                "message": "it hasn't said yet which labels it has", "for_secs": 4, "more": 1
            },
            "unschedulable": {"placed": 1, "wanted": 2, "reason": "no_room"},
            "volume_homes": ["node-1", "node-2"],
            "rollout_failed": {
                "fingerprint": "f", "node": "node-1", "reason": "exited", "at_unix_ms": 1
            },
            "rollout_waiting_on": [{
                "node": "node-2", "rollout": 3, "granted_at_unix_ms": 1, "reason": "drain"
            }],
            "drain_waiting": [{
                "app": serde_json::to_value(crate::meat::types::AppId::new("db", "prod")).unwrap(),
                "ordinal": 0, "reason": "no_room", "required": []
            }],
            "cpu_autoscale": {"replicas": 2, "max": 4},
            "standby": {
                "node": "node-3", "state": "stale", "max_loss_secs": 300, "fits": true,
                "new_volume": {"old_home": "node-1", "now_on": "node-2"},
                "failover_stuck": {"move_id": "m", "target": "node-3"},
                "whole_copy": {"node": "node-3", "may_lose_secs": 60}
            },
            "last_rehearsal": {
                "id": "r", "started_at_unix_ms": 1,
                "outcome": {"status": "failed", "code": "wrong_key", "reason": "no"},
                "cleanup": {"status": "unconfirmed", "reason": "slow"}
            }
        })
    }

    /// Adds a field to `value` and to every object in it, except the ones
    /// whose keys are data (`placements`) or the value's own name (`blocked`).
    fn add_a_field_everywhere(value: &mut serde_json::Value, key: &str) -> u32 {
        let mut added = 0;
        match value {
            serde_json::Value::Object(fields) if key != "placements" => {
                for (name, field) in fields.iter_mut() {
                    added += add_a_field_everywhere(field, name);
                }
                if key != "blocked" {
                    fields.insert(
                        "from_a_later_release".to_string(),
                        serde_json::json!({"a": 1}),
                    );
                    added += 1;
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    added += add_a_field_everywhere(item, "");
                }
            }
            _ => {}
        }
        added
    }

    /// #3485: an answer from a later 1.x release may have fields this one
    /// doesn't know, at any level. It reads the rest as ever.
    #[test]
    fn an_app_row_with_a_new_field_at_every_level_still_reads() {
        let plain: DesiredAppEvidence = serde_json::from_value(full_app_row()).unwrap();
        let mut later = full_app_row();
        assert_eq!(add_a_field_everywhere(&mut later, ""), 16);
        let read: DesiredAppEvidence = serde_json::from_value(later).unwrap();
        assert_eq!(read, plain);
        assert!(matches!(plain.blocked, Some(Reported::Known(_))));
        // And what it read goes out again as it came.
        let again = serde_json::to_value(&plain).unwrap();
        for (name, value) in full_app_row().as_object().unwrap() {
            assert_eq!(&again[name], value, "{name}");
        }
    }

    /// The answer's shortfall and the council's are two types that say the
    /// same: the JSON and the words are the stored record's (#3485).
    #[test]
    fn an_answers_shortfall_reads_as_the_councils_does() {
        use crate::meat::types::{UnplacedReason, Unschedulable};
        let stored = Unschedulable {
            placed: 1,
            wanted: 2,
            reason: UnplacedReason::NoRoom,
        };
        let answer = ReportedShortfall::from(stored);
        let json = serde_json::to_value(stored).unwrap();
        assert_eq!(serde_json::to_value(&answer).unwrap(), json);
        assert_eq!(answer.to_string(), stored.to_string());

        let mut later = json;
        later["since_unix_ms"] = 5.into();
        let read: ReportedShortfall = serde_json::from_value(later).unwrap();
        assert_eq!(read, answer);
    }

    /// A value this release doesn't know reads as unknown, and costs neither
    /// the rest of its row nor the next app's row (#3485).
    #[test]
    fn a_value_from_a_later_release_reads_as_unknown_beside_its_neighbours() {
        use crate::cluster::home_problem::VolumeHomeProblem;
        use crate::rehearsal::{LastCleanup, LastOutcome};
        let mut later = full_app_row();
        later["blocked"] = serde_json::json!({"DiskExceeded": {"limit": 1}});
        later["volume_home_problem"] = serde_json::json!({"status": "moving", "to": "node-4"});
        later["unschedulable"]["reason"] = "no_gpu_driver".into();
        later["drain_waiting"][0]["reason"] = "no_gpu_driver".into();
        later["rollout_waiting_on"][0]["reason"] = "window".into();
        later["standby"]["state"] = "scrubbing".into();
        later["last_rehearsal"]["outcome"] = serde_json::json!({"status": "skipped", "why": "x"});
        later["last_rehearsal"]["cleanup"] = serde_json::json!({"status": "kept"});
        let rows: Vec<DesiredAppEvidence> =
            serde_json::from_value(serde_json::json!([later, full_app_row()])).unwrap();

        let [row, neighbour] = rows.as_slice() else {
            panic!("two rows");
        };
        assert!(matches!(row.blocked, Some(Reported::Unknown(_))));
        assert_eq!(
            row.blocked.as_ref().unwrap().to_string(),
            "a value this release can't read (DiskExceeded)"
        );
        assert_eq!(row.volume_home_problem, VolumeHomeProblem::Unknown);
        let short = row.unschedulable.as_ref().unwrap();
        assert_eq!((short.placed, short.wanted), (1, 2));
        assert_eq!(
            short.to_string(),
            "placed 1 of 2 replicas: a value this release can't read (no_gpu_driver)"
        );
        assert!(row.drain_waiting[0].why().contains("no_gpu_driver"));
        assert_eq!(
            row.rollout_waiting_on[0].reason,
            crate::cluster::rollout::RolloutWaitReason::Unknown
        );
        let standby = row.standby.as_ref().unwrap();
        assert_eq!(standby.state, crate::standby::StandbyState::Unknown);
        assert_eq!(standby.max_loss_secs, 300);
        assert!(standby.needs_attention());
        let last = row.last_rehearsal.as_ref().unwrap();
        assert_eq!(last.outcome, LastOutcome::Unknown);
        assert_eq!(last.cleanup, LastCleanup::Unknown);

        let plain: DesiredAppEvidence = serde_json::from_value(full_app_row()).unwrap();
        assert_eq!(neighbour, &plain);
    }

    #[cfg(unix)]
    #[test]
    fn real_storage_paths_share_their_device_identity() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("logs");
        std::fs::create_dir(&nested).unwrap();
        let expected = format!("device:{:x}", std::fs::metadata(&nested).unwrap().dev());
        let evidence = collect_disk_usage(
            &[
                DiagnosticStoragePath {
                    domain: "data".into(),
                    path: directory.path().canonicalize().unwrap(),
                },
                DiagnosticStoragePath {
                    domain: "logs".into(),
                    path: nested.canonicalize().unwrap(),
                },
            ],
            10,
        );
        let disks = evidence.value().unwrap();
        assert_eq!(disks.len(), 2);
        assert!(
            disks
                .iter()
                .all(|disk| disk.filesystem_id.as_deref() == Some(expected.as_str()))
        );
    }

    #[test]
    fn disk_capacity_is_attributed_to_longest_matching_mount() {
        let paths = vec![
            DiagnosticStoragePath {
                domain: "images".to_string(),
                path: PathBuf::from("/srv/reliaburger/images"),
            },
            DiagnosticStoragePath {
                domain: "logs".to_string(),
                path: PathBuf::from("/var/log/reliaburger"),
            },
        ];
        let mounts = vec![
            MountCapacity {
                filesystem_id: None,
                mount: PathBuf::from("/"),
                total_bytes: 1000,
                available_bytes: 500,
            },
            MountCapacity {
                filesystem_id: None,
                mount: PathBuf::from("/srv"),
                total_bytes: 2000,
                available_bytes: 500,
            },
        ];

        let result = disk_usage_from_mounts(&paths, &mounts, 10);
        let values = result.value().unwrap();

        assert_eq!(values[0].storage_domain, "images");
        assert_eq!(values[0].used_percent, 75.0);
        assert_eq!(values[1].storage_domain, "logs");
        assert_eq!(values[1].used_percent, 50.0);
    }

    #[test]
    fn an_export_hold_lasts_from_the_first_failure_until_an_export_works() {
        let holds = ExportHolds::default();
        holds.record("logs", true, 100);
        holds.record("logs", true, 400);
        holds.record("metrics", false, 400);
        assert_eq!(
            holds.current(),
            [ExportHoldEvidence {
                storage_domain: "logs".to_string(),
                failing_since: 100,
            }]
        );
        holds.clone().record("logs", false, 700);
        assert!(holds.current().is_empty(), "a clone shares the record");
    }

    #[test]
    fn public_snapshot_never_serialises_paths_or_certificate_material() {
        let snapshot = LocalDiagnosticSnapshot {
            schema_version: LOCAL_DIAGNOSTIC_SCHEMA_VERSION,
            node_id: "node-1".to_string(),
            observed_at: 10,
            disks: DiagnosticSource::Available {
                observed_at: 10,
                value: vec![DiskUsageEvidence {
                    filesystem_id: None,
                    storage_domain: "images".to_string(),
                    used_bytes: 1,
                    total_bytes: 2,
                    used_percent: 50.0,
                }],
            },
            cpu_throttling: DiagnosticSource::Available {
                observed_at: 10,
                value: Vec::new(),
            },
            latency: DiagnosticSource::Available {
                observed_at: 10,
                value: Vec::new(),
            },
            certificates: DiagnosticSource::Degraded {
                observed_at: 10,
                value: vec![PublicCertificateMetadata {
                    certificate_kind: "node".to_string(),
                    identity: "node-1".to_string(),
                    issuer: "CN=node-ca".to_string(),
                    serial: "01".to_string(),
                    not_after: 20,
                    rotation_state: "restart_required".to_string(),
                    automatic_rotation: false,
                }],
                reason: "workload inventory is not exposed".to_string(),
            },
            backup: DiagnosticSource::Available {
                observed_at: 10,
                value: crate::council::backup::BackupStatus::NotConfigured,
            },
            export_holds: Vec::new(),
            image_collection: None,
            move_fence: None,
            archives_volumes: false,
        };

        let json = serde_json::to_string(&snapshot).unwrap();

        assert!(!json.contains("/var/lib"));
        assert!(!json.contains("certificate_der"));
        assert!(!json.contains("private"));
        assert!(json.contains("not_after"));
    }

    #[test]
    fn daemon_desire_tracks_live_membership_without_becoming_zero() {
        assert_eq!(desired_replica_count(Replicas::Fixed(3), 9), 3);
        assert_eq!(desired_replica_count(Replicas::DaemonSet, 4), 4);
        assert_eq!(desired_replica_count(Replicas::DaemonSet, 0), 1);
    }

    #[test]
    fn disk_capacity_is_bytes_from_the_filesystem() {
        // Pin sysinfo's unit against statvfs, read without sysinfo, so a
        // crate bump to KiB or to the wrong block size can't slip through.
        let path = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        let storage = [DiagnosticStoragePath {
            domain: "data".to_string(),
            path: path.clone(),
        }];
        let result = collect_disk_usage(&storage, 1);
        let evidence = &result.value().unwrap()[0];
        let stat = nix::sys::statvfs::statvfs(&path).unwrap();
        let expected = stat.blocks() as u64 * stat.fragment_size() as u64;
        if evidence.filesystem_id == filesystem_identity(&path) {
            // The mount sysinfo chose is the filesystem holding `path`.
            assert_eq!(evidence.total_bytes, expected);
        } else {
            // macOS splits the APFS root into a sealed system volume and a
            // data volume that share one container, so only the scale holds.
            let ratio = evidence.total_bytes as f64 / expected as f64;
            assert!(
                (0.5..2.0).contains(&ratio),
                "sysinfo says {} bytes, statvfs says {expected}",
                evidence.total_bytes
            );
        }
        assert!(evidence.used_bytes <= evidence.total_bytes);
    }

    fn row(
        timestamp: u64,
        name: &str,
        instance: &str,
        pid: u32,
        value: f64,
    ) -> (u64, String, String, f64) {
        let labels = serde_json::json!({
            "app": "shop/web", "namespace": "shop", "instance": instance,
            "node": "node-1", "pid": pid.to_string(),
        });
        (timestamp, name.to_string(), labels.to_string(), value)
    }

    fn bucket_row(
        timestamp: u64,
        name: &str,
        instance: &str,
        le: &str,
        value: f64,
    ) -> (u64, String, String, f64) {
        let labels = serde_json::json!({
            "app": "shop/web", "namespace": "shop", "instance": instance, "le": le,
        });
        (timestamp, name.to_string(), labels.to_string(), value)
    }

    /// #2849: each instance's latency buckets minute by minute, from the
    /// app's latency histogram, not its other histograms.
    #[test]
    fn latency_history_is_each_instances_bucket_rise_per_minute() {
        let latency = "http_request_duration_seconds_bucket";
        let mut rows = Vec::new();
        for (at, fast, all) in [(50, 0.0, 0.0), (70, 30.0, 40.0), (130, 50.0, 70.0)] {
            rows.push(bucket_row(at, latency, "web-0", "0.1", fast));
            rows.push(bucket_row(at, latency, "web-0", "+Inf", all));
            // A histogram that isn't latency is left out.
            rows.push(bucket_row(at, "payload_bytes_bucket", "web-0", "+Inf", all));
        }
        // The node's own histograms carry no app.
        rows.push((
            70,
            "job_task_duration_ms_bucket".to_string(),
            r#"{"le":"+Inf"}"#.to_string(),
            9.0,
        ));
        let history = latency_history(&rows);
        assert_eq!(history.len(), 1, "{history:?}");
        let web = &history[0];
        assert_eq!(
            (
                web.app.as_str(),
                web.namespace.as_str(),
                web.instance.as_str()
            ),
            ("web", "shop", "web-0")
        );
        assert_eq!(web.metric, "http_request_duration_seconds");
        assert_eq!(web.bounds, vec!["0.1", "+Inf"]);
        assert_eq!(
            web.minutes,
            vec![
                LatencyMinute {
                    minute: 60,
                    counts: vec![30.0, 40.0]
                },
                LatencyMinute {
                    minute: 120,
                    counts: vec![20.0, 30.0]
                },
            ]
        );
        // And back as load minutes: 40 requests in minute 60.
        let minutes = load_minutes(&web.bounds, &web.minutes);
        assert_eq!(minutes[0].requests(), 40.0);
        assert_eq!(minutes[0].buckets[1].upper_bound, f64::INFINITY);
    }

    /// #2847: the window's rise of each counter, per instance, from stored
    /// rows: 38 of 100 periods throttled is there after the load stopped.
    #[test]
    fn throttling_history_is_each_counters_rise_over_the_window() {
        let rows = vec![
            row(100, "process_cpu_periods_total", "web-0", 7, 1000.0),
            row(110, "process_cpu_periods_total", "web-0", 7, 1060.0),
            row(120, "process_cpu_periods_total", "web-0", 7, 1100.0),
            row(
                100,
                "process_cpu_throttled_periods_total",
                "web-0",
                7,
                300.0,
            ),
            row(
                120,
                "process_cpu_throttled_periods_total",
                "web-0",
                7,
                338.0,
            ),
            row(100, "process_cpu_throttled_seconds_total", "web-0", 7, 10.0),
            row(120, "process_cpu_throttled_seconds_total", "web-0", 7, 12.5),
        ];
        let limits = BTreeMap::from([("web-0".to_string(), 250)]);

        let history = cpu_throttle_history(&rows, 600, &limits);

        assert_eq!(
            history,
            [CpuThrottleEvidence {
                app: "web".to_string(),
                namespace: "shop".to_string(),
                instance: "web-0".to_string(),
                periods: 100,
                throttled_periods: 38,
                throttled_seconds: 2.5,
                window_seconds: 600,
                cpu_limit_millicores: Some(250),
                minutes: vec![
                    CpuThrottleMinute {
                        minute: 60,
                        periods: 60,
                        throttled_periods: 0,
                        throttled_seconds: 0.0,
                    },
                    CpuThrottleMinute {
                        minute: 120,
                        periods: 40,
                        throttled_periods: 38,
                        throttled_seconds: 2.5,
                    },
                ],
            }]
        );
    }

    /// #2880: each rise lands in the minute its later sample was taken in,
    /// so `relish wtf` can tell a burn that ended from one still going.
    #[test]
    fn throttling_history_splits_each_rise_into_its_minute() {
        let rows = vec![
            row(50, "process_cpu_periods_total", "web-0", 7, 0.0),
            row(60, "process_cpu_periods_total", "web-0", 7, 100.0),
            row(110, "process_cpu_periods_total", "web-0", 7, 600.0),
            row(130, "process_cpu_periods_total", "web-0", 7, 610.0),
            row(50, "process_cpu_throttled_periods_total", "web-0", 7, 0.0),
            row(60, "process_cpu_throttled_periods_total", "web-0", 7, 100.0),
            row(
                110,
                "process_cpu_throttled_periods_total",
                "web-0",
                7,
                600.0,
            ),
            row(
                130,
                "process_cpu_throttled_periods_total",
                "web-0",
                7,
                600.0,
            ),
        ];

        let history = cpu_throttle_history(&rows, 1200, &BTreeMap::new());

        let minutes: Vec<_> = history[0]
            .minutes
            .iter()
            .map(|minute| (minute.minute, minute.periods, minute.throttled_periods))
            .collect();
        assert_eq!(minutes, [(60, 600, 600), (120, 10, 0)]);
        assert_eq!(history[0].periods, 610);
    }

    /// A restarted instance's counters start again from zero under a new
    /// PID label, and a counter that resets under the same labels counts
    /// from zero: neither makes the rise negative.
    #[test]
    fn a_restart_adds_its_new_series_and_a_reset_counts_from_zero() {
        let rows = vec![
            row(100, "process_cpu_periods_total", "web-0", 7, 500.0),
            row(110, "process_cpu_periods_total", "web-0", 7, 600.0),
            row(120, "process_cpu_periods_total", "web-0", 8, 10.0),
            row(130, "process_cpu_periods_total", "web-0", 8, 60.0),
            row(100, "process_cpu_throttled_periods_total", "web-0", 7, 50.0),
            row(110, "process_cpu_throttled_periods_total", "web-0", 7, 80.0),
            row(120, "process_cpu_throttled_periods_total", "web-0", 7, 5.0),
        ];

        let history = cpu_throttle_history(&rows, 600, &BTreeMap::new());

        assert_eq!(history[0].periods, 150);
        assert_eq!(history[0].throttled_periods, 35);
        assert_eq!(history[0].cpu_limit_millicores, None);
    }

    /// #3369: an app with no instance on the node any more (deleted, or
    /// moved away) leaves its stored counters behind for the lookback;
    /// they mustn't name it in a throttling finding. An app that still has
    /// an instance here keeps its history, a replaced instance's too.
    #[test]
    fn throttling_of_an_app_no_longer_on_the_node_is_dropped() {
        let rows = vec![
            row(100, "process_cpu_periods_total", "web-0", 7, 500.0),
            row(110, "process_cpu_periods_total", "web-0", 7, 600.0),
            row(100, "process_cpu_periods_total", "web-1", 8, 500.0),
            row(110, "process_cpu_periods_total", "web-1", 8, 600.0),
        ];
        let history = cpu_throttle_history(&rows, 600, &BTreeMap::new());
        assert_eq!(history.len(), 2);

        let present = BTreeSet::from([("shop".to_string(), "web".to_string())]);
        let kept = drop_departed_apps(history.clone(), &present);
        assert_eq!(kept.len(), 2, "both instances of a present app stay");

        let elsewhere = BTreeSet::from([("default".to_string(), "web".to_string())]);
        assert!(drop_departed_apps(history.clone(), &elsewhere).is_empty());
        assert!(drop_departed_apps(history, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn cpu_max_reads_as_millicores_and_max_as_no_limit() {
        assert_eq!(parse_cpu_max("25000 100000\n"), Some(250));
        assert_eq!(parse_cpu_max("200000 100000"), Some(2000));
        assert_eq!(parse_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cpu_max(""), None);
    }
}
