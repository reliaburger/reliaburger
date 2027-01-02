use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Evidence collected from one diagnostic source.
///
/// `Degraded` retains usable partial facts. `Unavailable` means the source
/// should have answered but did not. `Unsupported` means the current API
/// cannot make the observation honestly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Evidence<T> {
    /// A timestamped observation from the source.
    Available {
        /// Unix timestamp, in seconds, when the source was read.
        observed_at: u64,
        /// The value returned by the source.
        value: T,
    },
    /// A complete, error-free observation which nonetheless carries an
    /// inherent, documented limitation.
    ///
    /// This is not a collection failure. The source answered fully; the caveat
    /// records a structural fact about the data, such as a bounded, non-durable
    /// history. It diagnoses exactly like `Available` but surfaces the caveat.
    AvailableWithCaveat {
        /// Unix timestamp, in seconds, when the source was read.
        observed_at: u64,
        /// The value returned by the source.
        value: T,
        /// The inherent limitation on the observation.
        caveat: String,
    },
    /// Usable observations whose inventory or freshness is incomplete.
    Degraded {
        /// Unix timestamp, in seconds, when the source was read.
        observed_at: u64,
        /// Facts which remain safe to diagnose.
        value: T,
        /// Why the source cannot support an unconditional OK result.
        reason: String,
    },
    /// A source which exists but could not be read.
    Unavailable {
        /// Concrete collection failure, suitable for an operator.
        reason: String,
    },
    /// A fact which this build cannot currently observe.
    Unsupported {
        /// Missing capability or telemetry contract.
        reason: String,
    },
}

impl<T> Evidence<T> {
    /// Construct an available observation.
    pub fn available(observed_at: u64, value: T) -> Self {
        Self::Available { observed_at, value }
    }

    /// Construct an available observation carrying an inherent limitation.
    pub fn available_with_caveat(observed_at: u64, value: T, caveat: impl Into<String>) -> Self {
        Self::AvailableWithCaveat {
            observed_at,
            value,
            caveat: caveat.into(),
        }
    }

    /// Return the observed value, when one exists.
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Available { value, .. }
            | Self::AvailableWithCaveat { value, .. }
            | Self::Degraded { value, .. } => Some(value),
            Self::Unavailable { .. } | Self::Unsupported { .. } => None,
        }
    }

    /// The reason a source could not reach an honest verdict, when it is one.
    ///
    /// An inherent caveat is not such a reason: a caveated source answered
    /// fully, so this returns `None` and the caveat surfaces separately.
    pub(crate) fn unknown_reason(&self) -> Option<&str> {
        match self {
            Self::Available { .. } | Self::AvailableWithCaveat { .. } => None,
            Self::Degraded { reason, .. }
            | Self::Unavailable { reason }
            | Self::Unsupported { reason } => Some(reason),
        }
    }

    /// The inherent limitation on an otherwise-complete observation.
    pub(crate) fn caveat(&self) -> Option<&str> {
        match self {
            Self::AvailableWithCaveat { caveat, .. } => Some(caveat),
            Self::Available { .. }
            | Self::Degraded { .. }
            | Self::Unavailable { .. }
            | Self::Unsupported { .. } => None,
        }
    }
}

/// Membership and reachability evidence for one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeObservation {
    /// Stable cluster node identifier.
    pub node_id: String,
    /// Membership state reported by Mustard.
    pub membership_state: String,
    /// Whether that node's authenticated Bun API answered collection.
    pub agent_reachable: bool,
    /// When the node relish asked first saw this one stop being alive,
    /// Unix milliseconds; `None` while it's alive or when that's unknown
    /// (#2826).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreachable_since_unix_ms: Option<u64>,
}

/// The Bun build one node runs, as its `/v1/version` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildObservation {
    /// Stable cluster node identifier.
    pub node_id: String,
    /// Cargo version, for example `v0.1.1`.
    pub version: String,
    /// Commit the binary was built from, when the build knew it.
    pub commit: Option<String>,
    /// SHA-256 of the running binary, when the node hashes it.
    pub binary_sha256: Option<String>,
    /// The appliance OS version; `None` off an appliance.
    #[serde(default)]
    pub os_version: Option<String>,
    /// The node's OS update in progress, or how the last one ended.
    #[serde(default)]
    pub os_update: crate::os::rollout::OsUpdateState,
    /// The first line of the node's `runc --version`; `None` on a node
    /// without runc, or one too old to say (#2897).
    #[serde(default)]
    pub runc_version: Option<String>,
}

/// Current council composition and liveness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilObservation {
    /// Whether this deployment uses a Raft council.
    pub enabled: bool,
    /// Configured council member count.
    pub member_count: usize,
    /// Council members whose Bun API answered collection.
    pub reachable_members: usize,
    /// Current leader node identifier, when one is elected.
    pub leader: Option<String>,
    /// Council members whose Bun API did not answer.
    #[serde(default)]
    pub missing_members: Vec<String>,
    /// Every node's own view of the council, to catch a split (#424).
    #[serde(default)]
    pub nodes: Vec<crate::relish::council_view::CouncilNodeObservation>,
}

/// One timestamped workload restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartObservation {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Instance which restarted, when the event identified it.
    pub instance: Option<String>,
    /// Unix timestamp, in seconds, of the restart.
    pub timestamp: u64,
    /// Human-readable restart reason.
    pub reason: String,
}

/// A host workload whose process owner died and that Bun couldn't stop
/// (#3102): its `orphaned-workload` event with outcome `refused`, with no
/// later event saying the instance stopped or started again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanRefusalObservation {
    /// The node it runs on.
    pub node: String,
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// The instance whose workload still runs.
    pub instance: String,
    /// The workload's process group, which can only be stopped by hand.
    pub process_group: Option<u32>,
    /// Why Bun couldn't stop it.
    pub refusal: String,
    /// Unix timestamp, in seconds, of the refusal.
    pub timestamp: u64,
}

/// An app that stopped on a node whose last snapshot of its volumes failed
/// every time (#3367): the node's `stop` event with `last_snapshot` =
/// `failed`, with no later event saying the app started there again or
/// someone took a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSnapshotFailureObservation {
    /// The node that holds the volumes.
    pub node: String,
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Why the last try failed.
    pub error: String,
    /// Unix timestamp, in seconds, of the last try.
    pub timestamp: u64,
}

/// A node that holds an app's managed volume and lacks a label the app
/// requires (#3457). The scheduler keeps the app there, or has it wait there,
/// because its data is there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MislabelledHomeObservation {
    /// The node that holds the volume.
    pub node: String,
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// The labels the app requires and the node doesn't have, as `key=value`.
    pub missing: Vec<String>,
    /// The live nodes that have every label the app requires: where `relish
    /// move` could take it.
    pub matching: Vec<String>,
}

/// One current or recent deploy operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployObservation {
    /// Stable operation identifier.
    pub operation_id: String,
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Version or image being deployed, when the operation exposes it.
    pub version: Option<String>,
    /// Unix timestamp, in seconds, when the operation started.
    pub started_at: u64,
    /// Current operation phase.
    pub phase: String,
    /// Whether the operation is still active.
    pub active: bool,
}

/// Current service availability evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceObservation {
    /// Service application name.
    pub app: String,
    /// Service namespace.
    pub namespace: String,
    /// Desired replica count from deployed configuration.
    pub desired_replicas: u32,
    /// Backends currently marked healthy.
    pub healthy_backends: usize,
    /// All backends currently present.
    pub total_backends: usize,
}

/// Desired and running replicas of one app, and where the scheduler put them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaObservation {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Desired replicas after resolving fixed versus daemon mode.
    pub desired_replicas: u32,
    /// Replicas the scheduler has placed, per node.
    pub placed: BTreeMap<String, u32>,
    /// Running instances, per node that answered.
    pub running: BTreeMap<String, u32>,
    /// Nodes whose instances could not be read.
    pub unanswered: Vec<String>,
    /// Why the scheduler won't place the app, when its namespace quota has
    /// no room for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    /// What's wrong with a node holding the app's managed volume, or that
    /// nobody can say (#3485).
    pub volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem,
    /// The draining nodes where `relish drain --force` holds a replica of
    /// the app stopped on its managed volume.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub force_stopped_on: Vec<String>,
    /// The nodes a council recovery holds the app on, each starting it
    /// only on a volume it already has (#3309).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_held_on: Vec<String>,
    /// The scheduler placed only some replicas, and why the rest have no
    /// node (#702). It's the scheduler's own value, so a dead node an app
    /// is pinned to can be told from a lack of room (#2809).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unschedulable: Option<crate::bun::diagnostics::ReportedShortfall>,
    /// The app's current spec failed to roll out on a node, so the leader
    /// holds the other nodes on the previous spec (#692).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_failed: Option<crate::meat::deploy_types::RolloutFailure>,
    /// Steps of the app's rollout held by nodes out of the cluster (#3082).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollout_waiting_on: Vec<crate::cluster::rollout::RolloutWait>,
    /// Instances the runtime refused to launch, with why (#881).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch_failures: Vec<LaunchFailureObservation>,
    /// Instances that aren't ready because their process exited and they're
    /// starting again, with how it ended: `exited with code 1` (#3444).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exited: Vec<LaunchFailureObservation>,
    /// Sidecars the node refused to start again beside a running instance,
    /// with why (#2335). `instance` names the sidecar.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_sidecars: Vec<LaunchFailureObservation>,
    /// Sidecars beside a running instance that keep crashing (#1315): in
    /// backoff or restarting after at least
    /// [`super::findings::SIDECAR_CRASH_LOOP_RESTARTS`] restarts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub crashing_sidecars: Vec<SidecarObservation>,
    /// Sidecars beside a running instance that are down short of a crash
    /// loop (#1315): failing their own health check (`not_ready`), or in
    /// backoff or restarting after fewer restarts than
    /// [`super::findings::SIDECAR_CRASH_LOOP_RESTARTS`]. `relish status`
    /// warns about each, so `wtf` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub down_sidecars: Vec<SidecarObservation>,
    /// Instances whose health is worth a look (#634): starting, not
    /// ready, or withdrawn at least once in the last hour.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health: Vec<HealthObservation>,
    /// Instances a node gave up on because they never passed their health
    /// check within their `startup_timeout`, and that haven't run since,
    /// with the node's `restart.never_healthy` message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub never_ready: Vec<LaunchFailureObservation>,
    /// The app's CPU autoscaler: the replicas it wants and its maximum
    /// (#2880). `None` when nothing scales the app on CPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_autoscale: Option<crate::bun::diagnostics::CpuAutoscaleEvidence>,
    /// The app's standby copy (#2114), as the leader read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby: Option<crate::standby::evidence::StandbyEvidence>,
    /// The app runs one replica with a managed volume and has no standby
    /// (#2114): its data is on one node only, unless that node uploads
    /// archives.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unprotected_volume: bool,
    /// The app's last recovery rehearsal (#632). `None` when it was never
    /// rehearsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rehearsal: Option<crate::rehearsal::LastRehearsal>,
}

impl ReplicaObservation {
    /// The node holding the app's managed volume, when it's out of the
    /// cluster.
    pub(super) fn volume_home_away(&self) -> Option<&str> {
        self.volume_home_problem
            .problem()
            .filter(|problem| problem.code == crate::cluster::home_problem::HomeProblemCode::Away)
            .map(|problem| problem.node.as_str())
    }
}

/// One sidecar as its node reports it (#1315).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarObservation {
    /// Node that reported it.
    pub node: String,
    /// The sidecar's runtime identity, `{instance}__sidecar-{name}`.
    pub sidecar: String,
    /// Where it is in its life.
    pub state: crate::bun::agent::SidecarState,
    /// How often it has restarted on its own.
    pub restart_count: u32,
}

/// One instance's health as its node reports it (#634).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthObservation {
    /// Node that reported the instance.
    pub node: String,
    /// Instance identifier.
    pub instance: String,
    /// Its phase, timings and check.
    pub health: crate::bun::health::InstanceHealth,
}

/// One instance the runtime refused to launch, such as for a missing binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchFailureObservation {
    /// Node that reported the instance.
    pub node: String,
    /// Instance identifier.
    pub instance: String,
    /// The runtime's reason, such as `binary not found: /usr/local/bin/app`.
    pub reason: String,
}

/// One active Smoker fault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultObservation {
    /// Fault identifier.
    pub id: u64,
    /// Fault type as reported by Smoker, for people.
    pub fault_type: String,
    /// The fault's type as data, which `wtf` reads what the fault does
    /// from (#2353).
    pub kind: crate::smoker::types::FaultType,
    /// Target resource.
    pub target: String,
    /// The app the fault acts on; `None` for a node fault (#2842).
    #[serde(default)]
    pub target_app: Option<String>,
    /// The target app's namespace; `None` for a node fault (#2843).
    #[serde(default)]
    pub namespace: Option<String>,
    /// For a delay or partition limited to one caller (`--from`), that
    /// caller (#2841).
    #[serde(default)]
    pub source_app: Option<String>,
    /// Principal which injected the fault.
    pub injected_by: String,
    /// Remaining lifetime, in seconds.
    pub remaining_seconds: u64,
    /// When it started, in Unix seconds (#2843).
    #[serde(default)]
    pub started_at: Option<u64>,
    /// How long it was asked to run, in seconds; zero for a kill.
    #[serde(default)]
    pub duration_seconds: Option<u64>,
    /// Why it was injected, from `--reason` or a scenario step.
    #[serde(default)]
    pub reason: Option<String>,
    /// The node whose copy `id` names: `relish fault clear ID --node NODE`
    /// clears it everywhere (#2876).
    #[serde(default)]
    pub node: Option<String>,
    /// Every node the fault is on: one injection is one observation,
    /// however many nodes hold a copy (#2876).
    #[serde(default)]
    pub nodes: Vec<String>,
}

/// One firing alert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertObservation {
    /// Application associated with the alert, when available.
    pub app: Option<String>,
    /// Namespace associated with the alert, when available.
    pub namespace: Option<String>,
    /// Alert text.
    pub message: String,
}

/// Current filesystem usage for one node and storage domain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskObservation {
    /// Node-local filesystem identity. Absent on older or unsupported reporters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_id: Option<String>,
    /// Node identifier.
    pub node_id: String,
    /// Configured storage domains sharing this filesystem.
    pub storage_domains: Vec<String>,
    /// Bytes currently consumed on the filesystem.
    pub used_bytes: u64,
    /// Total usable filesystem capacity in bytes.
    pub total_bytes: u64,
    /// Percentage of usable capacity currently consumed.
    pub used_percent: f64,
}

/// A node's store whose export is failing, so the node prunes none of it:
/// its size cap and retention are on hold until an export works (#2062).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportHoldObservation {
    /// Node identifier.
    pub node_id: String,
    /// `logs` or `metrics`.
    pub storage_domain: String,
    /// Unix seconds of the first failed export since one last worked.
    pub failing_since: u64,
}

/// A node whose image collection pass failed or was refused, so its
/// unpacked images aren't being removed (#2524).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageCollectionObservation {
    /// Node identifier.
    pub node_id: String,
    /// What went wrong with the last pass.
    pub problem: crate::grill::image::CollectionProblem,
    /// Unix seconds of the first pass with this problem since one worked.
    pub since: u64,
    /// Bytes the node's unpacked images take.
    pub unpacked_bytes: u64,
}

/// A managed volume that no app claims any more (#2121): its app was
/// deleted, no longer declares it, or keeps its volume on another node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanVolumeObservation {
    /// The node that holds it.
    pub node_id: String,
    /// The namespace of the app it was made for.
    pub namespace: String,
    /// The app it was made for.
    pub app: String,
    /// Its container mount path.
    pub path: String,
    /// Bytes it holds on the node's disk.
    pub disk_bytes: u64,
    /// Why no app claims it.
    pub reason: String,
    /// A removal started and didn't finish.
    pub removing: bool,
    /// The move or failover whose copy this node still owes for the volume
    /// (#3320): nothing is on disk, and the app doesn't start there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed_copy: Option<String>,
}

/// A move's tombstone whose move didn't complete (#3189): the move was
/// released or needs recovery, so the node keeps the old copy until
/// someone removes it, and it may be the replica's last good one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveTombstoneObservation {
    /// The node that holds it: the move's source.
    pub node_id: String,
    /// The namespace of the app it was made for.
    pub namespace: String,
    /// The app it was made for.
    pub app: String,
    /// The ordinal of the replica that moved.
    pub ordinal: u32,
    /// The tombstone's path in `relish volumes`
    /// (`/data.move-tombstone-m4-e2`).
    pub path: String,
    /// Bytes it holds on the node's disk.
    pub disk_bytes: u64,
    /// The move that set it aside.
    pub move_id: crate::moves::MoveId,
    /// How the move ended: `released` or `recovery-required`.
    pub phase: crate::moves::MovePhase,
    /// The node the move took the replica to.
    pub target: String,
    /// What kind of move set it aside: `cold`, `failover` or `restore`. A
    /// failover's or a restore's may hold writes the new copy doesn't have.
    pub mode: crate::moves::MoveMode,
    /// Why the move ended that way, in the council's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A node whose move fence keeps its placement reconciler from acting
/// (#3099 review F1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveFenceObservation {
    /// Node identifier.
    pub node_id: String,
    /// What's wrong.
    pub problem: crate::moves::fence::FenceProblem,
    /// Unix seconds since when.
    pub since: u64,
}

/// One instance's CPU throttling over a window of its stored history
/// (#2847): the increase of its cgroup's `cpu.stat` counters, as the
/// node's metrics store recorded them, so it's there after the peak.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuThrottleObservation {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Instance identifier.
    pub instance: String,
    /// Node that runs it.
    pub node: String,
    /// CFS periods in which it ran (`nr_periods`) over the window.
    pub periods: u64,
    /// Periods in which it ran out of quota (`nr_throttled`).
    pub throttled_periods: u64,
    /// Time it spent throttled, in seconds summed over CPUs.
    pub throttled_seconds: f64,
    /// The window, in seconds.
    pub window_seconds: u64,
    /// Its CPU limit in millicores, from the cgroup's `cpu.max`; `None`
    /// when it has none or has gone.
    pub cpu_limit_millicores: Option<u64>,
    /// The same counters minute by minute, oldest first (#2880).
    #[serde(default)]
    pub minutes: Vec<crate::bun::diagnostics::CpuThrottleMinute>,
}

/// One instance's latency histogram over a window of its stored history,
/// minute by minute (#2849): each bucket's increase per minute, so `wtf`
/// can add up an app's instances and relate its latency to its load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyObservation {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Instance identifier.
    pub instance: String,
    /// Node that runs it.
    pub node: String,
    /// The histogram read, by its base name.
    pub metric: String,
    /// The buckets' `le` labels, lowest first, `+Inf` last.
    pub bounds: Vec<String>,
    /// Bucket increases minute by minute, oldest first.
    pub minutes: Vec<crate::bun::diagnostics::LatencyMinute>,
}

/// Public certificate lifecycle metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertificateObservation {
    /// `node` or `workload`.
    pub certificate_kind: String,
    /// Certificate subject, SPIFFE ID or node identity.
    pub identity: String,
    /// X.509 issuer distinguished name.
    pub issuer: String,
    /// X.509 serial number in hexadecimal.
    pub serial: String,
    /// Unix timestamp, in seconds, when the certificate expires.
    pub not_after: u64,
    /// Current automatic rotation state.
    pub rotation_state: String,
    /// Whether Bun can rotate this leaf without restarting its consumer.
    pub automatic_rotation: bool,
}

/// Pickle listener and redundancy evidence for one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryObservation {
    /// Node identifier which supplied the evidence.
    pub node_id: String,
    /// Whether peer reachability and redundancy apply to this node.
    pub clustered: bool,
    /// Whether the registry listener entered its serving loop.
    pub ready: bool,
    /// Whether peers can reach the selected listener.
    pub peer_reachable: bool,
    /// Whether membership can satisfy the configured redundancy target.
    pub redundancy_possible: bool,
    /// Layers below their configured redundancy target.
    pub under_replicated_layers: usize,
    /// Images no live node can serve in full (`repository:tag`), as far as
    /// the node reported them.
    #[serde(default)]
    pub lost_images: Vec<String>,
    /// How many images are Lost, including any the report left unnamed.
    #[serde(default)]
    pub lost_image_count: usize,
    /// Whether the node's registry can't forward or replicate because the
    /// cluster runs plaintext transports (#792).
    #[serde(default)]
    pub needs_mtls: bool,
    /// The node's API listener when it doesn't cover the address the
    /// cluster calls it at, so peers and the node's own image pulls fail
    /// (#3032).
    #[serde(default)]
    pub api_listen_mismatch: Option<crate::pickle::capability::ApiListenMismatch>,
}

/// A recent application log line used only for correlation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogObservation {
    /// Application name.
    pub app: String,
    /// Application namespace.
    pub namespace: String,
    /// Unix timestamp, in seconds, of the log entry.
    pub timestamp: u64,
    /// Whether the source classified this as an error.
    pub is_error: bool,
    /// Log text.
    pub line: String,
}

/// Evidence used by cluster-wide diagnostic checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterEvidence {
    /// Membership plus authenticated per-node reachability.
    pub nodes: Evidence<Vec<NodeObservation>>,
    /// The Bun build each node runs.
    pub builds: Evidence<Vec<BuildObservation>>,
    /// Council composition and leader state.
    pub council: Evidence<CouncilObservation>,
    /// Active Smoker faults.
    pub faults: Evidence<Vec<FaultObservation>>,
    /// Per-node disk capacity evidence.
    pub disks: Evidence<Vec<DiskObservation>>,
    /// Stores whose export is failing, so their retention is on hold.
    pub export_holds: Evidence<Vec<ExportHoldObservation>>,
    /// Nodes whose image collection keeps failing or being refused.
    pub image_collection: Evidence<Vec<ImageCollectionObservation>>,
    /// Managed volumes no app claims any more, on every node.
    pub orphan_volumes: Evidence<Vec<OrphanVolumeObservation>>,
    /// Tombstones of moves that didn't complete, on every node (#3189).
    pub move_tombstones: Evidence<Vec<MoveTombstoneObservation>>,
    /// Nodes whose move fence keeps their placement reconciler from acting.
    pub move_fence: Evidence<Vec<MoveFenceObservation>>,
    /// The nodes whose snapshot schedule uploads volume archives (#2114),
    /// from each node that answered.
    pub archiving_nodes: Evidence<Vec<String>>,
    /// Safe public certificate metadata.
    pub certificates: Evidence<Vec<CertificateObservation>>,
    /// Per-node Pickle readiness and redundancy evidence.
    pub registry: Evidence<Vec<RegistryObservation>>,
    /// API token lifetimes, never secrets.
    pub tokens: Evidence<Vec<TokenObservation>>,
    /// Which namespaces exist and which nodes can keep them apart.
    pub isolation: Evidence<IsolationObservation>,
    /// GitOps warnings and each node's view of the cluster's configuration.
    pub gitops: Evidence<GitOpsObservation>,
    /// The cluster's ACME settings and each `acme` host's certificate
    /// (#1667). No key material.
    pub acme: Evidence<crate::wrapper::acme::status::AcmeStatus>,
    /// The failover addresses, their holders and, from the leader, why an
    /// unheld one is unheld (#2109).
    pub addresses: Evidence<crate::address::status::AddressListing>,
    /// What the policies in force would now say about every committed app
    /// and job (#1119), the report `relish policy audit` prints.
    pub policies: Evidence<crate::policy::audit::PolicyAudit>,
    /// Each node's council backup loop (#2016). Empty on a standalone node,
    /// which has no council to back up.
    pub backups: Evidence<Vec<BackupObservation>>,
    /// Job runs waiting because every node that could run them is withheld
    /// from new work (#2763).
    pub job_waits: Evidence<Vec<JobWaitObservation>>,
    /// The cordoned nodes, with every reason and who set it, and each
    /// draining node's drain (#656).
    pub cordons: Evidence<Vec<CordonObservation>>,
    /// What losing a node would do to every app, from the leader's
    /// scheduler (#631). An assessment the leader couldn't make is
    /// unavailable, with its reason.
    pub resilience: Evidence<crate::cluster::resilience::Assessment>,
    /// The moves in flight and the last ones that ended, as `relish move
    /// status` lists them (#3214), so an app a cold move stopped names the
    /// move. Only context for the replica checks: `wtf` reports no UNKNOWN
    /// when it can't be read.
    pub moves: Evidence<Vec<crate::moves::MoveRecord>>,
}

/// One cordoned node (#656): every reason the cordon record holds it for,
/// as `relish nodes` shows them, and its drain when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CordonObservation {
    /// Node identifier.
    pub node_id: String,
    /// Every reason it's cordoned for, with who set each and when.
    pub cordoned_by: Vec<crate::cluster::cordon::NodeCordon>,
    /// Where its drain stands, as `relish drain status` reads it from the
    /// leader; `None` when it isn't draining, or when the drain couldn't
    /// be read (the evidence is then degraded and says why).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<crate::cluster::drain::DrainStatus>,
    /// The rollout that's restarting it now; `None` when none is, when the
    /// one that holds it has stopped, or when that couldn't be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<NodeRestart>,
}

/// A node that a rollout under way is restarting (#3485).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRestart {
    /// The rollout's reason in the cordon record: `Upgrade` or `OsRollout`.
    pub by: crate::cluster::cordon::CordonReason,
    /// When it began on this node, in Unix seconds on the leader's clock;
    /// `None` when the rollout's record doesn't say.
    pub began_at: Option<u64>,
    /// How long the rollout itself gives a node to come back.
    pub allowed_secs: u64,
}

/// A job run waiting because every node that could run it is withheld,
/// from the leader's run list (#2763).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobWaitObservation {
    /// The run's id.
    pub batch_id: u64,
    /// The run's name.
    pub name: String,
    /// Its namespace.
    pub namespace: String,
    /// The leader's reason, naming each node and why it's withheld.
    pub reason: String,
    /// The withheld nodes, as `node (cause)`.
    pub nodes: Vec<String>,
}

/// One node's council backup loop, from its `GET /v1/diagnostics` (#2016).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupObservation {
    /// Node identifier.
    pub node_id: String,
    /// Whether the node is a council voter, and so may lead and export.
    pub is_council: bool,
    /// Whether the node led the council when wtf asked.
    pub is_leader: bool,
    /// What its backup loop is doing.
    pub status: crate::council::backup::BackupStatus,
}

/// What `relish wtf` checks about GitOps (#693).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOpsObservation {
    /// Whether the cluster has a GitOps configuration.
    pub configured: bool,
    /// The last sync's warnings: plaintext secrets in git (D8).
    pub warnings: Vec<String>,
    /// Nodes whose own `[gitops]` differs from the cluster's.
    pub differing_nodes: Vec<NodeGitOpsDifference>,
    /// Nodes that can't unseal the cluster's GitOps credentials.
    pub unreadable_nodes: Vec<NodeGitOpsUnreadable>,
}

/// A node whose `[gitops]` differs from the cluster's, and is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeGitOpsDifference {
    /// Node identifier.
    pub node_id: String,
    /// The settings that differ, by name.
    pub fields: Vec<String>,
}

/// A node that can't read the cluster's GitOps configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeGitOpsUnreadable {
    /// Node identifier.
    pub node_id: String,
    /// Why it can't.
    pub reason: String,
}

/// Namespace isolation across the cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolationObservation {
    /// Every namespace with a desired app.
    pub namespaces: Vec<String>,
    /// Whether each node that reported can enforce isolation.
    pub nodes: Vec<NodeIsolation>,
}

/// One node's ability to hold workloads to namespace isolation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeIsolation {
    /// Node identity.
    pub node_id: String,
    /// The node's live eBPF hooks and runtime can enforce isolation.
    pub enforced: bool,
}

/// One API token's lifetime, as `GET /v1/token/list` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenObservation {
    /// Token name.
    pub name: String,
    /// `admin`, `deployer` or `read-only`.
    pub role: String,
    /// A person's token or an agent's.
    #[serde(default)]
    pub kind: crate::sesame::types::TokenKind,
    /// When its current secret was issued, Unix seconds.
    pub created_at: u64,
    /// When it expires, Unix seconds; `None` for never.
    pub expires_at: Option<u64>,
}

/// Evidence used by application diagnostic checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplicationEvidence {
    /// Timestamped restart events.
    pub restarts: Evidence<Vec<RestartObservation>>,
    /// Active and recent deploy operations.
    pub deploys: Evidence<Vec<DeployObservation>>,
    /// Desired replicas and observed service backends.
    pub services: Evidence<Vec<ServiceObservation>>,
    /// Desired, placed and running replicas per app.
    pub replicas: Evidence<Vec<ReplicaObservation>>,
    /// Currently firing alerts.
    pub alerts: Evidence<Vec<AlertObservation>>,
    /// Actual cgroup throttled-time deltas.
    pub cpu_throttling: Evidence<Vec<CpuThrottleObservation>>,
    /// Recent logs for unhealthy applications.
    pub recent_logs: Evidence<Vec<LogObservation>>,
    /// Orphaned host workloads Bun refused to stop (#3102).
    pub orphan_refusals: Evidence<Vec<OrphanRefusalObservation>>,
    /// Stopped apps whose last snapshot failed (#3367).
    pub last_snapshot_failures: Evidence<Vec<LastSnapshotFailureObservation>>,
    /// Nodes that hold an app's volume and lack a label it requires (#3457).
    pub mislabelled_homes: Evidence<Vec<MislabelledHomeObservation>>,
}

/// Complete timestamped input to the pure diagnosis engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WtfInputs {
    /// Operator-visible cluster name.
    pub cluster_name: String,
    /// Unix timestamp, in seconds, used for all diagnostic windows.
    pub collected_at: u64,
    /// Optional application scope. Cluster-wide checks are omitted when set.
    pub app: Option<String>,
    /// Cluster-wide evidence.
    pub cluster: ClusterEvidence,
    /// Application evidence.
    pub applications: ApplicationEvidence,
}

/// A related event which helps explain a finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrelatedEvent {
    /// Unix timestamp, in seconds.
    pub timestamp: u64,
    /// Stable event kind, for example `deploy`, `restart` or `log`.
    pub kind: String,
    /// Human-readable event summary.
    pub message: String,
}

/// One critical or warning diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WtfFinding {
    /// Stable pattern identifier.
    pub id: String,
    /// Short operator-facing title.
    pub title: String,
    /// Supporting evidence.
    pub details: Vec<String>,
    /// Concrete next action.
    pub suggestion: String,
    /// Events correlated with the finding.
    pub correlated_events: Vec<CorrelatedEvent>,
    /// Resource affected by the finding.
    pub affected_resource: String,
    /// The finding that explains this one, when another finding does: an
    /// app pinned to a dead node names that node's `node-dead` finding
    /// (#2809). The id stays this finding's own, so a caller matching on it
    /// still does; the cause says where to start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<WtfCause>,
    /// On a `node-dead` finding, the apps the node strands, as
    /// `app.<name>/<namespace>`. Each of their findings names the node as
    /// its `cause` (#2809).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strands: Vec<String>,
}

// #2809.
/// The finding causing another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WtfCause {
    /// Its id, e.g. `node-dead`.
    pub id: String,
    /// Its resource, e.g. `node.node-3`.
    pub affected_resource: String,
    /// How.
    pub relation: CauseRelation,
}

/// How a dead node, a fault or a forced drain causes an app's finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CauseRelation {
    /// No live node has the app's required labels.
    Pinned,
    /// No other node can take it, e.g. for room.
    NoOtherPlacement,
    /// The node holds its volume.
    VolumeHome,
    /// The scheduler hasn't moved it yet.
    AwaitingReplacement,
    // #2842.
    /// An active Smoker fault acts on the app.
    Fault,
    // #656.
    /// A forced drain holds its replicas stopped.
    ForcedDrain,
}

/// A diagnostic check whose evidence could not be established.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WtfUnknown {
    /// Stable evidence source identifier.
    pub source: String,
    /// Why no verdict was possible.
    pub reason: String,
    /// Scope affected by the missing evidence.
    pub affected_resource: String,
}

/// A check which completed and found no problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WtfOk {
    /// Stable check identifier.
    pub id: String,
    /// Human-readable evidence-backed result.
    pub description: String,
}

/// Counts for each diagnostic outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WtfSummary {
    /// Critical finding count.
    pub critical_count: usize,
    /// Warning finding count.
    pub warning_count: usize,
    /// Unknown evidence count.
    pub unknown_count: usize,
    /// Successful check count.
    pub ok_count: usize,
}

/// Versioned output from `relish wtf`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WtfReport {
    /// Serialisation contract version.
    pub schema_version: u32,
    /// Cluster name supplied by the collector.
    pub cluster_name: String,
    /// Unix timestamp, in seconds, when evidence collection completed.
    pub collected_at: u64,
    /// Number of nodes represented by membership evidence.
    pub node_count: usize,
    /// Findings requiring immediate action.
    pub critical: Vec<WtfFinding>,
    /// Findings which need attention but do not prove an outage.
    pub warnings: Vec<WtfFinding>,
    /// Checks which could not reach an honest verdict.
    pub unknown: Vec<WtfUnknown>,
    /// Checks which completed successfully.
    pub ok: Vec<WtfOk>,
    /// Counts matching the four lists above.
    pub summary: WtfSummary,
}
