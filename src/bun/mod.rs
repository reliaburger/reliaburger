/// Bun — the per-node agent.
///
/// Manages workload instances on a single node: deploying containers,
/// supervising their lifecycle, running health checks, computing restart
/// backoff, detecting GPU hardware, and serving a local HTTP API.
pub mod acme;
pub mod addresses;
pub mod agent;
pub mod api;
pub mod audit;
pub mod authz;
pub mod batch;
pub mod build_runner;
pub mod capabilities;
pub mod cluster_export;
pub mod cluster_view;
pub mod consumer_owners;
mod control_fence;
pub mod decisions;
pub mod deploy_operations;
pub mod diagnostics;
pub mod discovery_owners;
pub mod disk_pressure;
mod egress_owners;
pub mod events;
pub mod exec_wire;
pub mod execution_budget;
pub mod failover;
mod fence_file;
pub mod gpu;
mod grant_fence;
pub mod health;
pub mod host_paths;
pub mod job_events;
pub mod leadership;
pub mod lease_fence;
pub mod lease_reaper;
pub mod live_attempts;
pub mod loop_meter;
pub mod loop_watchdog;
pub mod malloc_trim;
pub mod moves;
pub mod namespace_keys;
pub mod port_forward;
pub mod probe;
pub mod proposals;
pub mod readiness;
pub mod resident_code;
pub mod restart;
pub mod reusable_executor;
pub mod runtime_threads;
pub mod snapshot_worker;
pub mod spec_read;
pub mod standby;
#[cfg(test)]
mod standby_tests;
pub mod summary;
pub mod supervisor;
pub mod task_array_api;
pub mod task_array_leader;
pub mod task_array_node;
pub mod task_executor;
pub mod task_ledger;
#[cfg(all(feature = "ebpf", target_os = "linux"))]
pub mod task_namespace;
pub mod task_output;
pub mod task_rates;
pub mod task_result_index;
pub mod task_runtime;
pub mod testapp;
pub mod token_sweep;
pub mod top;
mod unanswered;
pub mod volume_maintenance;
pub mod volume_retirement;
pub mod withheld;
pub mod writer_leases;

pub use gpu::{GpuDetector, GpuInfo, NvidiaGpuDetector, StubGpuDetector};
pub use health::{HealthCheckConfig, HealthChecker, HealthCounters, HealthStatus, evaluate_result};
pub use restart::RestartPolicy;
pub use supervisor::{WorkloadInstance, WorkloadSupervisor};

use crate::grill::port::PortError;
use crate::grill::state::InvalidTransition;
use crate::grill::{GrillError, InstanceId};

/// Errors from Bun agent operations.
#[derive(Debug, thiserror::Error)]
pub enum BunError {
    /// Trusted dispatch attempted to change an existing execution owner.
    #[error("batch execution conflict: {0}")]
    BatchConflict(String),
    /// Predictable admission limit; existing executions remain available.
    #[error("batch execution capacity is unavailable: {0}")]
    BatchCapacity(String),

    /// Admission could not reserve all requested resource dimensions.
    /// `kind` says whether job work on the node is making room (#1967).
    #[error("{}", capacity_refusal(.requested, .available, *.kind))]
    Capacity {
        requested: crate::meat::Resources,
        available: crate::meat::Resources,
        kind: execution_budget::CapacityRefusalKind,
    },
    /// Durable job execution evidence cannot be established.
    #[error("job state is unavailable: {0}")]
    JobState(String),

    /// A schedule mutation cannot establish durable ownership.
    #[error("scheduled-job state is unavailable: {0}")]
    ScheduleState(String),

    /// Startup cannot establish the complete ownership inventory.
    #[error("cannot restore workload ownership: {0}")]
    AdoptionState(String),

    /// Runtime exit was confirmed, but durable ownership cleanup must retry.
    #[error("cannot retire artifacts for {instance_id}: {reason}")]
    RetirementState {
        instance_id: InstanceId,
        reason: String,
    },

    /// The leader hasn't confirmed a producer release yet: its request is
    /// still in flight, or other nodes haven't confirmed the endpoint's
    /// withdrawal, or this node's runtime inventory didn't answer in time
    /// (#2710). Asking again shortly is expected to succeed.
    #[error("cannot retire artifacts for {instance_id} yet: {reason}")]
    ProducerReleasePending {
        instance_id: InstanceId,
        reason: &'static str,
    },

    /// The cluster catalogue and routing views could not be confirmed together.
    #[error("cluster discovery publication failed: {0}")]
    ClusterPublication(String),

    /// Backend registration or publication failed, so deployment cannot report completion.
    #[error("cannot publish backend for {service}: {reason}")]
    BackendPublication {
        service: crate::onion::service_id::ServiceId,
        reason: String,
    },

    /// Kernel service withdrawal failed, so its workload ownership must remain.
    #[error("cannot retire backend for {service}: {reason}")]
    BackendRetirement {
        service: crate::onion::service_id::ServiceId,
        reason: String,
    },

    /// Destination permissions remain owned until their removal is confirmed.
    #[error("cannot retire destination grants for {service}: {reason}")]
    DestinationRetirement {
        service: crate::onion::service_id::ServiceId,
        reason: String,
    },

    /// An error from the container runtime.
    #[error(transparent)]
    Grill(#[from] GrillError),

    /// A port allocation error.
    #[error("port allocation failed: {0}")]
    Port(PortError),

    /// An invalid state transition was attempted.
    #[error("invalid state transition: {0}")]
    InvalidTransition(InvalidTransition),

    /// The requested workload instance does not exist.
    #[error("instance not found: {instance_id}")]
    InstanceNotFound { instance_id: InstanceId },

    /// The requested app does not exist in the given namespace.
    #[error("app {app_name:?} not found in namespace {namespace:?}")]
    AppNotFound { app_name: String, namespace: String },

    /// This node runs no running instance of the app (or not the one named
    /// `instance`). It says nothing about other nodes: an exec runs only in
    /// the answering node's own instances (#2764).
    #[error("{}", no_running_instance(.app_name, .namespace, .instance.as_deref(), None))]
    NotRunningHere {
        app_name: String,
        namespace: String,
        instance: Option<String>,
    },

    /// A deployment still owns mutations for the requested workload.
    #[error(
        "workload {namespace}/{app_name} is still owned by deploy {operation_id}; wait or cancel the deploy before stopping"
    )]
    WorkloadBusy {
        app_name: String,
        namespace: String,
        operation_id: deploy_operations::DeployOperationId,
    },

    /// Runtime exit could not be confirmed within the stop deadline.
    #[error("stop not confirmed for instance {instance_id}: {reason}")]
    StopUnconfirmed {
        instance_id: InstanceId,
        reason: &'static str,
    },

    /// Work a step needs is still running off the agent loop; asking again
    /// later finds it, finished or not, rather than starting it over.
    #[error("{work} is still running; try again shortly")]
    StillRunning { work: String },

    /// A sealed value can't be opened yet: the key of the workload's
    /// namespace isn't on this node. The agent loop answers this at once,
    /// and the deploy worker asks again, off the loop, until the key is
    /// here or its patience runs out (#3409).
    #[error("namespace {namespace}'s secret key hasn't reached this node yet")]
    SecretKeyPending { app_name: String, namespace: String },

    /// A stop this request joined, or was waiting on, did not complete.
    #[error("stop did not complete: {reason}")]
    StopIncomplete { reason: String },

    /// An `exec` did not finish within its deadline.
    #[error("exec in {namespace}/{app_name} timed out after {seconds}s")]
    ExecTimeout {
        app_name: String,
        namespace: String,
        seconds: u64,
    },

    /// A health check was configured but the app has no port to probe.
    #[error("app {app_name:?} has a health check but no port")]
    NoPortForHealthCheck { app_name: String },

    /// Deploy was rejected (e.g. process workload binary not in allowlist).
    #[error("deploy failed for {app_name:?}: {reason}")]
    DeployFailed { app_name: String, reason: String },
    /// A restart's host-path check gave no answer in time, or couldn't run
    /// (#2335). Not a refusal: the next attempt asks again.
    #[error("the host path check for {instance_id} didn't finish: {reason}")]
    HostPathUnanswered {
        instance_id: InstanceId,
        reason: String,
    },
    /// The prerequisite's observed nonzero status was durably settled.
    #[error("run_before job {app_name} exited with {code}")]
    PrerequisiteFailed { app_name: String, code: i32 },

    /// A fault injection was rejected (safety rail, or unsupported on
    /// this platform / without the eBPF feature).
    #[error("fault rejected: {reason}")]
    FaultRejected { reason: String },

    /// A volume snapshot operation failed (unsupported filesystem,
    /// missing snapshot, running app on restore, btrfs failure).
    #[error("snapshot: {0}")]
    Snapshot(crate::grill::snapshot::SnapshotError),

    /// The workload has exceeded its restart limit.
    #[error(
        "instance {instance_id} exceeded restart limit: {restart_count}/{max_restarts} restarts"
    )]
    RestartLimitExceeded {
        instance_id: InstanceId,
        restart_count: u32,
        max_restarts: u32,
    },

    /// An init container failed during startup.
    #[error("init container {init_index} failed for instance {instance_id}: {reason}")]
    InitContainerFailed {
        instance_id: InstanceId,
        init_index: usize,
        /// How it failed, with the runtime's captured stderr tail when it has one.
        reason: String,
    },

    /// A security or identity operation failed.
    #[error("security error: {reason}")]
    SecurityError { reason: String },

    /// All bounded connectivity-trace execution slots are occupied.
    #[error("too many connectivity traces are already running on this node")]
    TraceBusy,

    /// A self-upgrade operation failed.
    #[error(transparent)]
    Upgrade(#[from] crate::upgrade::UpgradeError),

    /// Self-upgrade is not configured on this node.
    #[error("self-upgrade is not available on this node (no upgrade manager)")]
    UpgradesUnavailable,
}

/// What a node says when it has no running instance to exec in (#2764):
/// `no running instance of app "web" in namespace "default" on node
/// "node-1"`, with the instance after "instance" when one was asked for.
/// `node` is `None` for a node with no cluster name, which says "this node".
pub fn no_running_instance(
    app_name: &str,
    namespace: &str,
    instance: Option<&str>,
    node: Option<&str>,
) -> String {
    let instance = instance
        .map(|instance| format!(" {instance:?}"))
        .unwrap_or_default();
    let node = node
        .map(|node| format!("node {node:?}"))
        .unwrap_or_else(|| "this node".to_string());
    format!(
        "no running instance{instance} of app {app_name:?} in namespace {namespace:?} on {node}"
    )
}

crate::error_chain::cause_from!(
    BunError::Port(PortError),
    BunError::InvalidTransition(InvalidTransition),
    BunError::Snapshot(crate::grill::snapshot::SnapshotError),
);

/// The status an `ApplyEvent::Error` carries when a node refused an app
/// while its job work makes room for it (#1967): 503, try again shortly.
/// The placement reconciler retries every few seconds and the leader keeps
/// the placement.
pub const CAPACITY_YIELDING_STATUS: u16 = 503;

/// The status an `ApplyEvent::Error` carries when a node has no room for an
/// app, however much job work gives back: 507, insufficient resources. The
/// placement reconciler backs off to at most 30 s while the leader moves
/// the replica.
pub const CAPACITY_FULL_STATUS: u16 = 507;

impl BunError {
    /// The status a deploy stream's `Error` event carries for this error,
    /// if it has one of its own.
    pub fn apply_status(&self) -> Option<u16> {
        match self {
            BunError::Capacity {
                kind: execution_budget::CapacityRefusalKind::Yielding,
                ..
            } => Some(CAPACITY_YIELDING_STATUS),
            BunError::Capacity {
                kind: execution_budget::CapacityRefusalKind::Full,
                ..
            } => Some(CAPACITY_FULL_STATUS),
            _ => None,
        }
    }

    /// Why the runtime refused to launch, if a refused launch is what failed
    /// (#881, #905).
    pub fn launch_problem(&self) -> Option<&crate::grill::LaunchProblem> {
        match self {
            BunError::Grill(error) => error.launch_problem(),
            _ => None,
        }
    }
}

/// The message for [`BunError::Capacity`]. A node's budget doesn't limit
/// GPUs (GPU admission is a separate check), so it holds `u32::MAX` of them.
/// Printing that read as a corrupt value, so the GPU count shows only when
/// the request asks for GPUs.
fn capacity_refusal(
    requested: &crate::meat::Resources,
    available: &crate::meat::Resources,
    kind: execution_budget::CapacityRefusalKind,
) -> String {
    let text = |resources: &crate::meat::Resources| {
        let cpu_and_memory = format!(
            "cpu={}m mem={}Mi",
            resources.cpu_millicores,
            resources.memory_bytes / (1024 * 1024)
        );
        if requested.gpus == 0 {
            cpu_and_memory
        } else {
            format!("{cpu_and_memory} gpus={}", resources.gpus)
        }
    };
    let yielding = match kind {
        execution_budget::CapacityRefusalKind::Yielding => {
            "; job work on this node is making room for it"
        }
        execution_budget::CapacityRefusalKind::Full => "",
    };
    format!(
        "node capacity cannot admit {}; available {}{yielding}",
        text(requested),
        text(available)
    )
}

#[cfg(test)]
mod capacity_message_tests {
    use super::BunError;
    use crate::meat::Resources;

    /// #967: the refusal printed `gpus=4294967295`, the budget's
    /// unlimited-GPU value, for an app that asked for none.
    #[test]
    fn capacity_refusal_leaves_out_gpus_the_app_does_not_request() {
        let error = BunError::Capacity {
            requested: Resources::new(100, 32 << 20, 0),
            available: Resources::new(95, 6 << 20, u32::MAX),
            kind: super::execution_budget::CapacityRefusalKind::Full,
        };
        assert_eq!(
            error.to_string(),
            "node capacity cannot admit cpu=100m mem=32Mi; available cpu=95m mem=6Mi"
        );
    }

    #[test]
    fn capacity_refusal_shows_gpus_when_the_app_requests_them() {
        let error = BunError::Capacity {
            requested: Resources::new(100, 32 << 20, 2),
            available: Resources::new(95, 6 << 20, 1),
            kind: super::execution_budget::CapacityRefusalKind::Full,
        };
        assert_eq!(
            error.to_string(),
            "node capacity cannot admit cpu=100m mem=32Mi gpus=2; available cpu=95m mem=6Mi gpus=1"
        );
    }

    #[test]
    fn a_yielding_refusal_says_job_work_is_making_room() {
        let error = BunError::Capacity {
            requested: Resources::new(100, 32 << 20, 0),
            available: Resources::new(95, 6 << 20, 0),
            kind: super::execution_budget::CapacityRefusalKind::Yielding,
        };
        assert!(
            error
                .to_string()
                .ends_with("; job work on this node is making room for it")
        );
        assert_eq!(error.apply_status(), Some(super::CAPACITY_YIELDING_STATUS));
    }
}

pub mod job_api;
/// Common deployment admission and durable hook settlement.
pub mod job_apply;
mod job_store;
