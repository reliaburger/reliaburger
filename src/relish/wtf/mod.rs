//! Deterministic cluster diagnosis for `relish wtf`.
//!
//! Collection is deliberately separate from diagnosis. The collector records
//! what it observed, including unavailable and unsupported sources, while the
//! pure engine turns that evidence into a stable report.

mod causes;
pub mod checks;
mod collect;
mod diagnose;
pub mod findings;
mod model;

pub use collect::{collect, collect_with_latency};
pub(crate) use collect::{fault_observation, node_client};
#[cfg(test)]
pub(crate) use diagnose::tests::{forced_drain_inputs, timed_out_drain_inputs};
pub use diagnose::{AppLatency, app_latencies, check_environment, check_latency, diagnose};
pub use model::{
    AlertObservation, ApplicationEvidence, BackupObservation, BuildObservation, CauseRelation,
    CertificateObservation, ClusterEvidence, CordonObservation, CorrelatedEvent,
    CouncilObservation, CpuThrottleObservation, DeployObservation, DiskObservation, Evidence,
    ExportHoldObservation, FaultObservation, GitOpsObservation, HealthObservation,
    ImageCollectionObservation, IsolationObservation, JobWaitObservation,
    LastSnapshotFailureObservation, LatencyObservation, LaunchFailureObservation, LogObservation,
    MislabelledHomeObservation, MoveFenceObservation, MoveTombstoneObservation,
    NodeGitOpsDifference, NodeGitOpsUnreadable, NodeIsolation, NodeObservation, NodeRestart,
    OrphanRefusalObservation, OrphanVolumeObservation, RegistryObservation, ReplicaObservation,
    RestartObservation, ServiceObservation, SidecarObservation, TokenObservation, WtfCause,
    WtfFinding, WtfInputs, WtfOk, WtfReport, WtfSummary, WtfUnknown,
};

/// Current serialised `wtf` report contract.
pub const WTF_SCHEMA_VERSION: u32 = 1;
