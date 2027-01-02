/// Shared cluster types used by Mustard, Raft, and Meat.
///
/// These newtypes prevent accidentally mixing up identifiers
/// (a `NodeId` is not an `AppId` is not an `InstanceId`) and
/// give the scheduler a concrete vocabulary for resource tracking
/// and placement decisions.
use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// NodeId
// ---------------------------------------------------------------------------

/// Unique identifier for a node in the cluster.
///
/// Typically the hostname or a user-configured name. Distinct from
/// `InstanceId`, which identifies a container instance *within* a node.
#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct NodeId(pub String);

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl NodeId {
    /// Create a new `NodeId` from a string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

// ---------------------------------------------------------------------------
// AppId
// ---------------------------------------------------------------------------

/// Unique identifier for an application within a namespace.
///
/// Combines the app name and namespace so the scheduler can distinguish
/// between apps with the same name in different namespaces.
#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct AppId {
    pub name: String,
    pub namespace: String,
}

impl fmt::Display for AppId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

impl AppId {
    /// Create a new `AppId`.
    pub fn new(name: impl Into<String>, namespace: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            namespace: namespace.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

/// Resource quantities in base units.
///
/// CPU is in millicores (1000m = 1 core), memory in bytes, GPUs as
/// whole device count. All arithmetic is saturating to prevent overflow
/// panics in scheduling calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Resources {
    /// CPU in millicores (e.g. 500 = 0.5 cores).
    pub cpu_millicores: u64,
    /// Memory in bytes.
    pub memory_bytes: u64,
    /// Number of GPUs.
    pub gpus: u32,
}

impl Resources {
    /// Create a new `Resources` with the given values.
    pub fn new(cpu_millicores: u64, memory_bytes: u64, gpus: u32) -> Self {
        Self {
            cpu_millicores,
            memory_bytes,
            gpus,
        }
    }

    /// Returns `true` if `self` can satisfy `required`.
    ///
    /// Every field of `self` must be >= the corresponding field in `required`.
    pub fn fits(&self, required: &Resources) -> bool {
        self.cpu_millicores >= required.cpu_millicores
            && self.memory_bytes >= required.memory_bytes
            && self.gpus >= required.gpus
    }

    /// Subtract `other` from `self`, saturating at zero.
    ///
    /// Used when allocating resources: the remaining capacity is
    /// `total.saturating_sub(allocated)`.
    pub fn saturating_sub(&self, other: &Resources) -> Resources {
        Resources {
            cpu_millicores: self.cpu_millicores.saturating_sub(other.cpu_millicores),
            memory_bytes: self.memory_bytes.saturating_sub(other.memory_bytes),
            gpus: self.gpus.saturating_sub(other.gpus),
        }
    }

    /// Add `other` to `self`, saturating at the maximum value.
    pub fn saturating_add(&self, other: &Resources) -> Resources {
        Resources {
            cpu_millicores: self.cpu_millicores.saturating_add(other.cpu_millicores),
            memory_bytes: self.memory_bytes.saturating_add(other.memory_bytes),
            gpus: self.gpus.saturating_add(other.gpus),
        }
    }

    /// `self` times `count`, each field saturating at its maximum value.
    pub fn saturating_mul(&self, count: u32) -> Resources {
        Resources {
            cpu_millicores: self.cpu_millicores.saturating_mul(u64::from(count)),
            memory_bytes: self.memory_bytes.saturating_mul(u64::from(count)),
            gpus: self.gpus.saturating_mul(count),
        }
    }

    /// Returns `true` if all fields are zero.
    pub fn is_zero(&self) -> bool {
        self.cpu_millicores == 0 && self.memory_bytes == 0 && self.gpus == 0
    }
}

impl fmt::Display for Resources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cpu={}m mem={}Mi gpus={}",
            self.cpu_millicores,
            self.memory_bytes / (1024 * 1024),
            self.gpus
        )
    }
}

// ---------------------------------------------------------------------------
// NodeCapacity
// ---------------------------------------------------------------------------

/// A node's total and reserved resources, plus its labels.
///
/// The scheduler uses this to compute allocatable capacity and
/// evaluate placement constraints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCapacity {
    /// Node identity.
    pub node_id: NodeId,
    /// Address for cluster communication.
    pub address: SocketAddr,
    /// Total hardware resources on this node.
    pub total: Resources,
    /// Resources reserved for the OS and Bun agent.
    pub reserved: Resources,
    /// Resources currently allocated to running workloads.
    pub allocated: Resources,
    /// Node labels for placement constraints.
    pub labels: BTreeMap<String, String>,
}

impl NodeCapacity {
    /// Resources available for scheduling new workloads.
    ///
    /// `allocatable = total - reserved - allocated`
    pub fn allocatable(&self) -> Resources {
        self.total
            .saturating_sub(&self.reserved)
            .saturating_sub(&self.allocated)
    }

    /// Returns `true` if this node can accommodate the given resource request.
    pub fn can_fit(&self, required: &Resources) -> bool {
        self.allocatable().fits(required)
    }
}

/// Which nodes the scheduler prefers for an app, from `[app.NAME.placement]
/// strategy`: the emptiest (`"spread"`, the default) or the fullest
/// (`"pack"`). Either way one app's replicas go to the nodes running fewest
/// of them first (#2859).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlacementStrategy {
    /// Prefer the node least used after placement, as Kubernetes'
    /// `LeastAllocated` does.
    #[default]
    Spread,
    /// Prefer the node most used after placement, leaving others empty for
    /// big workloads.
    Pack,
}

impl PlacementStrategy {
    /// Whether this is the default, so a spec that doesn't set it doesn't
    /// write it.
    pub fn is_spread(&self) -> bool {
        *self == Self::Spread
    }
}

impl fmt::Display for PlacementStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Spread => "spread",
            Self::Pack => "pack",
        })
    }
}

// ---------------------------------------------------------------------------
// SchedulingDecision
// ---------------------------------------------------------------------------

/// A placement decision made by the Meat scheduler.
///
/// Records where each replica of an app should run, so the
/// decision can be committed to the Raft log and replicated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingDecision {
    /// The app being scheduled.
    pub app_id: AppId,
    /// Ordered list of node assignments (one per replica).
    pub placements: Vec<Placement>,
}

/// The most decisions one placement pass may carry. The council refuses a
/// larger `SchedulingDecisions` entry, and the leader's planner stops adding
/// decisions here, so a pass that touches more apps commits the first ones
/// and leaves the rest for the next tick (#2366).
pub const MAX_PASS_DECISIONS: usize = 4096;

/// The most placements, summed over its decisions, one placement pass may
/// carry. A pass of a single decision may hold more: an app is never too big
/// to place on its own, only too big to share a pass (#2366).
pub const MAX_PASS_PLACEMENTS: usize = 131_072;

/// The council's answer to a placement pass planned against a log position
/// that another entry has since moved. The pass is stale, not wrong: the
/// leader plans it again from fresh state (#2369).
pub const PASS_REVISION_CHANGED: &str = "admission revision changed";

/// A single replica placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    /// Which node this replica is assigned to.
    pub node_id: NodeId,
    /// Resources reserved for this replica.
    pub resources: Resources,
    /// The replica's ordinal, unique within the app across the whole
    /// cluster. The node names the instance after it (`{app}-{ordinal}`),
    /// and the replica keeps it for as long as it lives (#398).
    pub ordinal: u32,
}

/// Why the scheduler couldn't place a replica: the first hard constraint
/// that left no node, checked in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnplacedReason {
    /// No node is ready to take new work.
    NoReadyNode,
    /// No ready node carries every `required` placement label.
    NoLabelMatch,
    /// The app runs an image (its own or an init container's), and no ready
    /// node with the labels runs containers: they all run `--runtime
    /// process` (#914).
    NoContainerRuntime,
    /// No ready node with the labels can enforce what the app needs: an
    /// egress allowlist, internal DNS, its host binary in
    /// `[process_workloads] allowed_binaries`, its secret providers, or its
    /// runtime knobs in `[runtime]` (#1122).
    NoCapableNode,
    /// It's a host app, and every node that could run it already runs a
    /// host app, this one or another, on the port it listens on (#2611).
    HostPortTaken,
    /// Every node that could run it is short of CPU, memory or GPUs.
    NoRoom,
    /// Every node is cordoned (#2106): the cordon record keeps new work off
    /// them all. Appended last, after the variants older entries name.
    EveryNodeCordoned,
    /// The app has a standby (#2114), and no ready node with its labels
    /// that could otherwise run it has its volumes directory on Btrfs.
    NoVolumeSnapshots,
    /// The app has a standby, and no ready node with the labels can stop it
    /// when its workload owner dies, as its writer lease needs: they all
    /// run rootless runc, Apple Container or host processes outside a
    /// cgroup of their own (#3284).
    NoWriterLease,
}

impl fmt::Display for UnplacedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            UnplacedReason::NoReadyNode => "no node is ready",
            UnplacedReason::NoLabelMatch => "no ready node has its required labels",
            UnplacedReason::NoContainerRuntime => {
                "no ready node has a container runtime to run its image"
            }
            UnplacedReason::NoCapableNode => {
                "no ready node can enforce its egress or DNS needs, run its host binary, \
                 call its secret providers or allow its runtime knobs"
            }
            UnplacedReason::HostPortTaken => {
                "every node that could run it already has its port taken"
            }
            UnplacedReason::NoRoom => "no node that can run it has room",
            UnplacedReason::EveryNodeCordoned => "every node is cordoned; relish nodes says why",
            UnplacedReason::NoVolumeSnapshots => {
                "it has [standby], and no ready node that could run it has its volumes \
                 directory on Btrfs"
            }
            UnplacedReason::NoWriterLease => {
                "it has a standby, and no ready node can stop it if its workload owner dies \
                 (rootless runc can't); it needs a node on rootful runc"
            }
        })
    }
}

/// An app the scheduler placed only part of (#702). The leader records it in
/// council state, so `relish apps` and `relish wtf` can say why replicas
/// are missing, and clears it once every replica is placed.
///
/// `R` is the reason's type: the scheduler's own in council state, and one
/// that can be unknown in an answer from a node on a later release
/// ([`ReportedShortfall`](crate::bun::diagnostics::ReportedShortfall)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unschedulable<R = UnplacedReason> {
    /// Replicas placed.
    pub placed: u32,
    /// Replicas wanted.
    pub wanted: u32,
    /// Why the rest have no node.
    pub reason: R,
}

impl From<Unschedulable> for crate::bun::diagnostics::ReportedShortfall {
    fn from(short: Unschedulable) -> Self {
        Self {
            placed: short.placed,
            wanted: short.wanted,
            reason: short.reason.into(),
        }
    }
}

impl<R: fmt::Display> fmt::Display for Unschedulable<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "placed {} of {} replicas: {}",
            self.placed, self.wanted, self.reason
        )
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- NodeId ---------------------------------------------------------------

    #[test]
    fn node_id_equality() {
        let a = NodeId::new("node-1");
        let b = NodeId::new("node-1");
        let c = NodeId::new("node-2");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn node_id_hashing() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(NodeId::new("node-1"));
        set.insert(NodeId::new("node-1"));
        set.insert(NodeId::new("node-2"));
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn node_id_display() {
        let id = NodeId::new("worker-42");
        assert_eq!(id.to_string(), "worker-42");
    }

    #[test]
    fn node_id_ordering() {
        let a = NodeId::new("alpha");
        let b = NodeId::new("beta");
        assert!(a < b);
    }

    #[test]
    fn node_id_serialisation_round_trip() {
        let id = NodeId::new("node-1");
        let json = serde_json::to_string(&id).unwrap();
        let decoded: NodeId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, decoded);
    }

    // -- AppId ----------------------------------------------------------------

    #[test]
    fn app_id_equality() {
        let a = AppId::new("web", "production");
        let b = AppId::new("web", "production");
        let c = AppId::new("web", "staging");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn app_id_display() {
        let id = AppId::new("redis", "default");
        assert_eq!(id.to_string(), "default/redis");
    }

    #[test]
    fn app_id_same_name_different_namespace() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(AppId::new("web", "prod"));
        set.insert(AppId::new("web", "staging"));
        assert_eq!(set.len(), 2);
    }

    // -- Resources ------------------------------------------------------------

    #[test]
    fn resources_fits_when_sufficient() {
        let available = Resources::new(4000, 8 * 1024 * 1024 * 1024, 2);
        let required = Resources::new(2000, 4 * 1024 * 1024 * 1024, 1);
        assert!(available.fits(&required));
    }

    #[test]
    fn resources_does_not_fit_when_cpu_insufficient() {
        let available = Resources::new(1000, 8 * 1024 * 1024 * 1024, 2);
        let required = Resources::new(2000, 4 * 1024 * 1024 * 1024, 1);
        assert!(!available.fits(&required));
    }

    #[test]
    fn resources_does_not_fit_when_memory_insufficient() {
        let available = Resources::new(4000, 2 * 1024 * 1024 * 1024, 2);
        let required = Resources::new(2000, 4 * 1024 * 1024 * 1024, 1);
        assert!(!available.fits(&required));
    }

    #[test]
    fn resources_does_not_fit_when_gpu_insufficient() {
        let available = Resources::new(4000, 8 * 1024 * 1024 * 1024, 0);
        let required = Resources::new(2000, 4 * 1024 * 1024 * 1024, 1);
        assert!(!available.fits(&required));
    }

    #[test]
    fn resources_fits_exact_match() {
        let r = Resources::new(1000, 512 * 1024 * 1024, 1);
        assert!(r.fits(&r));
    }

    #[test]
    fn resources_saturating_sub() {
        let total = Resources::new(4000, 8 * 1024 * 1024 * 1024, 2);
        let used = Resources::new(3000, 6 * 1024 * 1024 * 1024, 1);
        let remaining = total.saturating_sub(&used);
        assert_eq!(remaining.cpu_millicores, 1000);
        assert_eq!(remaining.memory_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(remaining.gpus, 1);
    }

    #[test]
    fn resources_saturating_sub_clamps_at_zero() {
        let small = Resources::new(1000, 1024, 0);
        let large = Resources::new(2000, 2048, 1);
        let result = small.saturating_sub(&large);
        assert_eq!(result.cpu_millicores, 0);
        assert_eq!(result.memory_bytes, 0);
        assert_eq!(result.gpus, 0);
    }

    #[test]
    fn resources_saturating_add() {
        let a = Resources::new(1000, 512 * 1024 * 1024, 1);
        let b = Resources::new(2000, 256 * 1024 * 1024, 1);
        let sum = a.saturating_add(&b);
        assert_eq!(sum.cpu_millicores, 3000);
        assert_eq!(sum.memory_bytes, 768 * 1024 * 1024);
        assert_eq!(sum.gpus, 2);
    }

    #[test]
    fn resources_is_zero() {
        assert!(Resources::default().is_zero());
        assert!(!Resources::new(1, 0, 0).is_zero());
    }

    #[test]
    fn resources_display() {
        let r = Resources::new(2000, 4 * 1024 * 1024 * 1024, 1);
        assert_eq!(r.to_string(), "cpu=2000m mem=4096Mi gpus=1");
    }

    #[test]
    fn resources_serialisation_round_trip() {
        let r = Resources::new(500, 1024 * 1024, 0);
        let json = serde_json::to_string(&r).unwrap();
        let decoded: Resources = serde_json::from_str(&json).unwrap();
        assert_eq!(r, decoded);
    }

    // -- NodeCapacity ---------------------------------------------------------

    #[test]
    fn node_capacity_allocatable() {
        let cap = NodeCapacity {
            node_id: NodeId::new("node-1"),
            address: "127.0.0.1:9444".parse().unwrap(),
            total: Resources::new(8000, 16 * 1024 * 1024 * 1024, 4),
            reserved: Resources::new(500, 512 * 1024 * 1024, 0),
            allocated: Resources::new(3000, 8 * 1024 * 1024 * 1024, 2),
            labels: BTreeMap::new(),
        };
        let alloc = cap.allocatable();
        assert_eq!(alloc.cpu_millicores, 4500);
        assert_eq!(
            alloc.memory_bytes,
            (16 * 1024 - 512 - 8 * 1024) * 1024 * 1024
        );
        assert_eq!(alloc.gpus, 2);
    }

    #[test]
    fn node_capacity_allocatable_saturates() {
        // allocated exceeds total-reserved: allocatable should be 0, not underflow
        let cap = NodeCapacity {
            node_id: NodeId::new("overloaded"),
            address: "127.0.0.1:9444".parse().unwrap(),
            total: Resources::new(4000, 4 * 1024 * 1024 * 1024, 1),
            reserved: Resources::new(500, 512 * 1024 * 1024, 0),
            allocated: Resources::new(4000, 4 * 1024 * 1024 * 1024, 2),
            labels: BTreeMap::new(),
        };
        let alloc = cap.allocatable();
        assert_eq!(alloc.cpu_millicores, 0);
        assert_eq!(alloc.memory_bytes, 0);
        assert_eq!(alloc.gpus, 0);
    }

    #[test]
    fn node_capacity_can_fit() {
        let cap = NodeCapacity {
            node_id: NodeId::new("node-1"),
            address: "127.0.0.1:9444".parse().unwrap(),
            total: Resources::new(8000, 16 * 1024 * 1024 * 1024, 2),
            reserved: Resources::new(500, 512 * 1024 * 1024, 0),
            allocated: Resources::new(2000, 4 * 1024 * 1024 * 1024, 0),
            labels: BTreeMap::new(),
        };
        let small = Resources::new(1000, 1024 * 1024 * 1024, 1);
        let large = Resources::new(8000, 16 * 1024 * 1024 * 1024, 4);
        assert!(cap.can_fit(&small));
        assert!(!cap.can_fit(&large));
    }

    // -- SchedulingDecision ---------------------------------------------------

    #[test]
    fn scheduling_decision_serialisation_round_trip() {
        let decision = SchedulingDecision {
            app_id: AppId::new("web", "production"),
            placements: vec![
                Placement {
                    node_id: NodeId::new("node-1"),
                    resources: Resources::new(500, 256 * 1024 * 1024, 0),
                    ordinal: 0,
                },
                Placement {
                    node_id: NodeId::new("node-2"),
                    resources: Resources::new(500, 256 * 1024 * 1024, 0),
                    ordinal: 1,
                },
            ],
        };
        let json = serde_json::to_string(&decision).unwrap();
        let decoded: SchedulingDecision = serde_json::from_str(&json).unwrap();
        assert_eq!(decision, decoded);
    }

    #[test]
    fn scheduling_decision_distinct_nodes() {
        use std::collections::HashSet;
        let decision = SchedulingDecision {
            app_id: AppId::new("web", "default"),
            placements: vec![
                Placement {
                    node_id: NodeId::new("node-1"),
                    resources: Resources::default(),
                    ordinal: 0,
                },
                Placement {
                    node_id: NodeId::new("node-2"),
                    resources: Resources::default(),
                    ordinal: 1,
                },
                Placement {
                    node_id: NodeId::new("node-3"),
                    resources: Resources::default(),
                    ordinal: 2,
                },
            ],
        };
        let unique_nodes: HashSet<&NodeId> =
            decision.placements.iter().map(|p| &p.node_id).collect();
        assert_eq!(unique_nodes.len(), 3);
    }
}
