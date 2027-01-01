/// Meat scheduler.
///
/// Handles multi-node workload placement decisions. The scheduler runs
/// on the leader node and uses a four-phase pipeline (Filter → Score →
/// Select → Commit) to place replicas across the cluster.
pub mod admission;
pub mod autoscaler;
pub mod batch_ids;
pub mod cluster_state;
pub mod cron;
pub mod deploy_types;
pub mod filter;
pub mod index_set;
pub mod job_capability;
pub mod latency_histogram;
pub mod node_labels;
pub mod quota;
pub mod scheduler;
pub mod score;
pub mod task_array;
pub mod task_array_state;
pub mod task_array_store;
pub mod types;

pub use cluster_state::{ClusterStateCache, SchedulerNodeState};
pub use node_labels::{LabelMatch, NodeLabels};
pub use quota::{NamespaceQuota, NamespaceUsage, QuotaError, check_quota};
pub use scheduler::{ScheduleError, Scheduler};
pub use types::{AppId, NodeCapacity, NodeId, Placement, Resources, SchedulingDecision};

/// Reusable job definitions and durable trigger provenance.
pub mod job;

/// Durable deployment intent for the common job execution path.
pub mod job_deploy;
