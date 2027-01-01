/// Smoker fault injection types.
///
/// Core data structures for the fault injection engine. These types
/// are shared between the agent (which executes faults) and the CLI
/// (which parses and submits them).
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// FaultId
// ---------------------------------------------------------------------------

/// Unique identifier for an active fault.
///
/// Monotonically increasing per node. Two faults on different nodes
/// may share the same numeric ID — that's fine, because faults are
/// always scoped to a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FaultId(pub u64);

impl fmt::Display for FaultId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "fault-{}", self.0)
    }
}

/// The injection a fault is a copy of (#2876).
///
/// One request can land on several nodes: a network fault goes to every
/// node that runs a caller, a workload fault to every node that runs a
/// target. Each node keeps its own copy under its own local [`FaultId`],
/// so the copies are told apart from each other but kept together by this
/// stamp: the node and local id of the injection's first copy. The first
/// copy carries no stamp; it *is* the injection.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InjectionId {
    /// The node holding the injection's first copy.
    pub node: String,
    /// That copy's local fault id.
    pub id: u64,
}

// ---------------------------------------------------------------------------
// FaultType
// ---------------------------------------------------------------------------

/// The type of fault being injected.
///
/// Connect-time network faults (Drop, Partition) require eBPF on Linux.
/// Delay is a netem qdisc on each caller container's interface, so it needs
/// Linux traffic control and runc's per-container network namespaces;
/// Bandwidth is not implemented yet. DnsNxdomain is a network fault too, but it
/// acts in the userspace DNS responder (Onion's `.internal` resolver),
/// not the kernel, so it works wherever the responder runs. Resource
/// faults (CpuStress, MemoryPressure, DiskIoThrottle) require cgroups on
/// Linux. Process faults (Kill, Pause, Resume) work on all platforms.
/// NodeDrain and NodeKill need a cluster runtime; NodePressure additionally
/// needs an explicitly enabled Linux cgroup-v2 pressure controller.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
#[serde(deny_unknown_fields)]
pub enum FaultType {
    /// Add latency to traffic towards the target service.
    Delay {
        /// Delay in nanoseconds.
        delay_ns: u64,
        /// Jitter range in nanoseconds (+/- random).
        jitter_ns: u64,
        /// Source app whose traffic is delayed (in the fault's namespace);
        /// `None` delays every caller.
        #[serde(default)]
        source_app: Option<String>,
    },

    /// Fail a percentage of connections with EPERM.
    Drop {
        /// Percentage of connections to drop (0-100).
        probability: u8,
    },

    /// Return NXDOMAIN for DNS resolution of the target service.
    DnsNxdomain,

    /// Block traffic from a specific source service to the target.
    Partition {
        /// Source app name (the caller that gets blocked). Bun resolves its
        /// cgroups itself; `None` blocks every caller.
        source_app: Option<String>,
    },

    /// Cut the target node off from named peers on the gossip and Raft
    /// transports.
    ///
    /// This is distinct from a service-to-service eBPF partition: only this
    /// variant can remove a council voter from quorum.
    CouncilPartition {
        /// Node names the target stops talking to.
        peers: Vec<String>,
    },

    /// Throttle bandwidth to the target service.
    Bandwidth {
        /// Maximum throughput in bytes per second.
        bytes_per_sec: u64,
    },

    /// Consume a percentage of the target's CPU quota.
    CpuStress {
        /// How much of the cgroup CPU to consume (0-100).
        percentage: u8,
        /// Optionally limit stress to this many cores.
        cores: Option<u32>,
    },

    /// Push memory usage toward the target's memory limit.
    MemoryPressure {
        /// How full to push memory (0-100).
        percentage: u8,
    },

    /// Throttle disk I/O via blkio cgroup.
    DiskIoThrottle {
        /// Read+write bandwidth limit in bytes per second.
        bytes_per_sec: u64,
        /// If true, only throttle writes.
        #[serde(default)]
        write_only: bool,
    },

    /// Send SIGKILL to target instances.
    Kill {
        /// How many instances to kill (0 = all matching).
        #[serde(default)]
        count: u32,
    },

    /// Send SIGSTOP to freeze target instances.
    Pause,

    /// Send SIGCONT to unfreeze previously paused instances.
    Resume,

    /// Simulate graceful node departure.
    NodeDrain,

    /// Simulate abrupt node failure.
    NodeKill {
        /// If true, also stop all containers on the node.
        #[serde(default)]
        kill_containers: bool,
    },

    /// Consume bounded CPU and memory capacity on one node.
    NodePressure {
        /// Percentage of total node CPU capacity to consume (0 disables CPU).
        cpu_percentage: u8,
        /// Target percentage of total node memory usage (0 disables memory).
        memory_percentage: u8,
    },
}

impl FaultType {
    /// Whether this fault takes effect once and carries no meaningful
    /// duration. Kill and Resume are one-shot signals; everything else lives
    /// for a bounded window, so duration limits apply to them.
    pub fn is_instantaneous(&self) -> bool {
        matches!(self, FaultType::Kill { .. } | FaultType::Resume)
    }

    /// Whether applying or reversing this fault changes node-level cluster
    /// state and therefore needs the `alter_node_state` permission.
    pub fn is_node_operation(&self) -> bool {
        matches!(
            self,
            Self::NodeDrain | Self::NodeKill { .. } | Self::CouncilPartition { .. }
        )
    }

    /// Whether reversing this fault needs an Admin-only operation grant, so a
    /// general Deployer clear (`clear_workload_faults` / `clear_by_service`)
    /// must leave it alone. Node operations need `alter_node_state`; node
    /// pressure needs `saturate_capacity` — both Admin-class, unlike workload
    /// faults. `NodePressure` is deliberately *not* an `is_node_operation`, so
    /// it must be named explicitly or a blanket clear would reverse it.
    pub fn requires_admin_reversal(&self) -> bool {
        self.is_node_operation() || matches!(self, Self::NodePressure { .. })
    }

    /// Whether the fault acts on the *callers* of its target rather than on
    /// the target's own processes.
    ///
    /// Network faults take effect where a connection starts: the eBPF connect
    /// hook, the traffic-control qdisc and the DNS responder all run on the
    /// caller's node. So these faults are installed on the nodes that run the
    /// callers, not on the nodes that run the target.
    pub fn acts_on_callers(&self) -> bool {
        matches!(
            self,
            Self::Delay { .. }
                | Self::Drop { .. }
                | Self::DnsNxdomain
                | Self::Partition { .. }
                | Self::Bandwidth { .. }
        )
    }

    /// The one caller app a network fault is limited to, if any. `None`
    /// means every caller of the target.
    pub fn source_app(&self) -> Option<&str> {
        match self {
            Self::Delay { source_app, .. } | Self::Partition { source_app } => {
                source_app.as_deref()
            }
            _ => None,
        }
    }

    /// Whether the fault must be routed to a named node.
    pub fn is_node_targeted(&self) -> bool {
        matches!(
            self,
            Self::NodeDrain
                | Self::NodeKill { .. }
                | Self::NodePressure { .. }
                | Self::CouncilPartition { .. }
        )
    }
}

impl fmt::Display for FaultType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delay {
                delay_ns,
                jitter_ns,
                source_app,
            } => {
                let delay_ms = *delay_ns / 1_000_000;
                write!(f, "delay {delay_ms}ms")?;
                if *jitter_ns > 0 {
                    let jitter_ms = *jitter_ns / 1_000_000;
                    write!(f, " +/-{jitter_ms}ms")?;
                }
                match source_app {
                    Some(source) => write!(f, " from {source}"),
                    None => Ok(()),
                }
            }
            Self::Drop { probability } => write!(f, "drop {probability}%"),
            Self::DnsNxdomain => write!(f, "dns nxdomain"),
            Self::Partition { source_app, .. } => {
                if let Some(src) = source_app {
                    write!(f, "partition from {src}")
                } else {
                    write!(f, "partition (all callers)")
                }
            }
            Self::CouncilPartition { peers } => {
                write!(f, "council-partition from {}", peers.join(","))
            }
            Self::Bandwidth { bytes_per_sec } => {
                // The parser reads megabits/s (`1mbps` = 125_000 bytes/s), so
                // invert that here rather than dividing by 1024² — otherwise
                // `1mbps` echoes back as `0mbps`.
                let mbps = *bytes_per_sec * 8 / 1_000_000;
                write!(f, "bandwidth {mbps}mbps")
            }
            Self::CpuStress { percentage, cores } => {
                if let Some(c) = cores {
                    write!(f, "cpu {percentage}% ({c} cores)")
                } else {
                    write!(f, "cpu {percentage}%")
                }
            }
            Self::MemoryPressure { percentage } => write!(f, "memory {percentage}%"),
            Self::DiskIoThrottle {
                bytes_per_sec,
                write_only,
            } => {
                // Megabits/s, matching the parser (see Bandwidth above).
                let mbps = *bytes_per_sec * 8 / 1_000_000;
                if *write_only {
                    write!(f, "disk-io {mbps}mbps (writes only)")
                } else {
                    write!(f, "disk-io {mbps}mbps")
                }
            }
            Self::Kill { count } => {
                if *count == 0 {
                    write!(f, "kill (all)")
                } else {
                    write!(f, "kill {count}")
                }
            }
            Self::Pause => write!(f, "pause"),
            Self::Resume => write!(f, "resume"),
            Self::NodeDrain => write!(f, "node-drain"),
            Self::NodeKill { kill_containers } => {
                if *kill_containers {
                    write!(f, "node-kill (with containers)")
                } else {
                    write!(f, "node-kill")
                }
            }
            Self::NodePressure {
                cpu_percentage,
                memory_percentage,
            } => write!(
                f,
                "node-pressure (cpu {cpu_percentage}%, memory {memory_percentage}%)"
            ),
        }
    }
}

impl FaultType {
    /// Whether this fault type requires the eBPF data path (Linux only with
    /// the `ebpf` feature).
    ///
    /// `DnsNxdomain` is deliberately *not* here. DNS resolution moved to the
    /// userspace `.internal` responder (the in-kernel DNS eBPF object was
    /// never loaded), so the fault takes effect there and needs no eBPF. It
    /// used to be listed, which made it look implemented while it silently did
    /// nothing (the 12b.6 gate caught this).
    ///
    /// `Delay` isn't here either: it is a netem qdisc on each caller's
    /// interface, which needs traffic control, not the connect hook.
    pub fn requires_ebpf(&self) -> bool {
        matches!(
            self,
            Self::Drop { .. } | Self::Partition { .. } | Self::Bandwidth { .. }
        )
    }

    /// Library classification of fault types that require Linux cgroups.
    /// This does not establish admission: Bun checks live runtime capabilities
    /// and the target's actual cgroup when applying a fault.
    pub fn requires_cgroups(&self) -> bool {
        matches!(
            self,
            Self::CpuStress { .. } | Self::MemoryPressure { .. } | Self::DiskIoThrottle { .. }
        )
    }
}

// ---------------------------------------------------------------------------
// WorkloadKind
// ---------------------------------------------------------------------------

/// What kind of workload a fault targets.
///
/// The replica-minimum rail exists to keep a long-running service up, so it
/// applies only to apps. A job or a task-array attempt is meant to finish,
/// and a killed attempt is retried under its own policy, so the rail stands
/// aside for them. The API works this out from live evidence and overwrites
/// whatever a caller sent: a caller can't relabel an app as a job to dodge
/// the rail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    /// A long-running app with replicas.
    #[default]
    App,
    /// A job: a run of one task.
    Job,
    /// A task array: a run of many indexed tasks.
    TaskArray,
}

impl WorkloadKind {
    /// Whether the workload runs to completion rather than staying up.
    pub fn runs_to_completion(self) -> bool {
        matches!(self, Self::Job | Self::TaskArray)
    }

    /// The kind of a run with `task_count` tasks.
    pub fn of_run(task_count: u32) -> Self {
        if task_count == 1 {
            Self::Job
        } else {
            Self::TaskArray
        }
    }
}

impl fmt::Display for WorkloadKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::App => write!(f, "app"),
            Self::Job => write!(f, "job"),
            Self::TaskArray => write!(f, "task array"),
        }
    }
}

// ---------------------------------------------------------------------------
// FaultReversal
// ---------------------------------------------------------------------------

/// The transport addresses a council partition inserted into this node's
/// blocklists, so its heal removes exactly those.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PartitionBlock {
    /// Gossip addresses added to the gossip blocklist.
    pub gossip: Vec<std::net::SocketAddr>,
    /// Raft addresses added to the Raft blocklist.
    pub raft: Vec<std::net::SocketAddr>,
}

/// State captured when a persistent fault is applied, so clearing or expiring
/// it can put the target back exactly as it was.
///
/// Network faults record nothing here: the agent converges their kernel state
/// on the active fault set (see `smoker::network`). Process Kill has nothing
/// to undo, so it carries `None`. Resource faults and Pause, which leave a
/// durable change on the target instance's cgroup or process, record what to
/// restore here. The field is runtime-only: it never crosses the wire
/// (`#[serde(skip)]` on the rule), because a Bun restart already drops every
/// active fault and starts clean.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum FaultReversal {
    /// Nothing to undo (Kill and honest-rejection faults).
    #[default]
    None,
    /// A CPU-stress cap: restore each instance's saved `cpu.max`.
    CpuMax(Vec<(String, String)>),
    /// A memory-pressure squeeze: restore each instance's saved `memory.high`.
    MemoryHigh(Vec<(String, String)>),
    /// A disk-I/O throttle: lift the `io.max` cap on each instance's cgroup.
    DiskIo {
        /// `(instance cgroup path, device major:minor)` pairs to un-throttle.
        instances: Vec<(String, String)>,
    },
    /// A Pause: SIGCONT every instance that was frozen.
    Pause(Vec<i32>),
    /// A council partition: unblock exactly the addresses it blocked.
    ///
    /// Stored as addresses, not peer ids: a partitioned node marks its
    /// peers Dead and stops listing them, so a heal that looked them up
    /// in the live membership would find nobody to unblock (#1820).
    Partition(PartitionBlock),
    /// A scheduler drain: restore readiness when the final drain owner clears.
    NodeDrain,
    /// A simulated node failure: reopen gossip, Raft and reporting transports.
    NodeQuiesce,
    /// Bounded node-capacity consumers: terminate the owned helper and cgroup.
    NodePressure,
}

// ---------------------------------------------------------------------------
// FaultRule
// ---------------------------------------------------------------------------

/// A single fault rule, as stored in the agent's fault registry.
///
/// Combines the fault type with its target, timing, and provenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultRule {
    /// Unique fault identifier (monotonically increasing per node).
    pub id: FaultId,
    /// What kind of fault to inject.
    pub fault_type: FaultType,
    /// Target service name (e.g. "redis", "api", "payment-service").
    pub target_service: String,
    /// Namespace of the target service. Every workload fault carries one;
    /// node faults, which have no service, carry `None`.
    pub namespace: Option<String>,
    /// Optional: target a specific instance by name (e.g. "redis-1").
    pub target_instance: Option<String>,
    /// What kind of workload the target is.
    #[serde(default)]
    pub workload: WorkloadKind,
    /// Optional: the one task of a job or task array to target.
    #[serde(default)]
    pub task_index: Option<u32>,
    /// Optional: restrict fault to a specific node.
    pub target_node: Option<String>,
    /// When this fault was activated (monotonic clock, nanoseconds).
    pub activated_at_ns: u64,
    /// When this fault was activated, in Unix seconds (wall clock). The
    /// monotonic `activated_at_ns` counts from boot, so it can't be shown
    /// to a person; this can.
    #[serde(default)]
    pub started_at_unix_secs: u64,
    /// When this fault expires (monotonic clock, nanoseconds).
    pub expires_at_ns: u64,
    /// Duration in nanoseconds (for display and audit).
    pub duration_ns: u64,
    /// Who injected this fault.
    pub injected_by: String,
    /// The kind of credential that injected it, and an agent's sponsor.
    #[serde(default)]
    pub author: Option<FaultAuthor>,
    /// Human-readable reason (from --reason flag), at most
    /// [`MAX_FAULT_REASON_CHARS`] characters.
    pub reason: Option<String>,
    /// The injection this fault is a copy of, when one request put it on
    /// several nodes and this isn't the first copy (#2876).
    #[serde(default)]
    pub injection: Option<InjectionId>,
    /// Runtime-only reversal state, captured when the fault is applied so
    /// clear/expiry can undo a persistent effect. Never serialised.
    #[serde(skip)]
    pub reversal: FaultReversal,
}

/// Hard ceiling on a fault's lifetime (O17): 24 hours. A chaos fault is a
/// bounded experiment, not a permanent config change; clamping here guarantees
/// even an absurd `--duration` still expires.
pub const MAX_FAULT_DURATION_NS: u64 = 24 * 3600 * 1_000_000_000;

/// The longest `--reason` a fault takes, in characters (#2843). A reason is
/// a sentence for the person who finds the fault later; it rides in the
/// fault list, the audit record and, for a node fault, the council's
/// reservation, so it stays short.
pub const MAX_FAULT_REASON_CHARS: usize = 256;

/// Check a fault's reason against [`MAX_FAULT_REASON_CHARS`]. No reason is
/// fine.
pub fn check_fault_reason(reason: Option<&str>) -> Result<(), String> {
    match reason {
        Some(reason) if reason.chars().count() > MAX_FAULT_REASON_CHARS => Err(format!(
            "a fault's reason is at most {MAX_FAULT_REASON_CHARS} characters, this one has {}",
            reason.chars().count()
        )),
        _ => Ok(()),
    }
}

/// How long a kill stays on its node's fault list, counting the replicas it
/// killed as out of service (#2151). Smoker answers a kill once the signal is
/// sent, but the instance reads `running` until the agent's sweep sees it
/// exit, so without this a second kill a moment later is judged against
/// replicas that are already gone and can take the last one. Ten seconds
/// covers the sweep with room to spare; a replica that restarts sooner is
/// counted as out a little longer, which only makes the rail stricter.
pub const KILL_SETTLE: std::time::Duration = std::time::Duration::from_secs(10);

/// The replicas a fault takes out of service while it's on the list, for
/// the replica-minimum rail: one for a pause, the count for a kill (a kill
/// of every replica counts as more than any service has), none otherwise.
/// A network or resource fault leaves its replicas serving.
pub fn replicas_out_of_service(fault_type: &FaultType) -> u32 {
    // Every variant is named, with no `_` arm, so a new fault type doesn't
    // compile until someone decides whether it takes replicas out.
    match fault_type {
        FaultType::Pause => 1,
        FaultType::Kill { count: 0 } => KILL_ALL_REPLICAS,
        FaultType::Kill { count } => *count,
        // Traffic and resource faults slow or fail requests; the replicas
        // stay up and keep serving.
        FaultType::Delay { .. }
        | FaultType::Drop { .. }
        | FaultType::DnsNxdomain
        | FaultType::Partition { .. }
        | FaultType::Bandwidth { .. }
        | FaultType::CpuStress { .. }
        | FaultType::MemoryPressure { .. }
        | FaultType::DiskIoThrottle { .. } => 0,
        // A resume puts a paused replica back.
        FaultType::Resume => 0,
        // Node faults target a node, not a service's replicas, and aren't
        // judged by this per-service rail.
        FaultType::CouncilPartition { .. }
        | FaultType::NodeDrain
        | FaultType::NodeKill { .. }
        | FaultType::NodePressure { .. } => 0,
    }
}

/// What a kill of every replica counts as: more replicas than a service
/// has, but small enough that adding a few never overflows a `u32`.
const KILL_ALL_REPLICAS: u32 = u16::MAX as u32;

/// A recent kill the replica-minimum rail still counts as taking replicas
/// out of service, because it's younger than [`KILL_SETTLE`] (#2833).
///
/// The refusal names each one, so a person or an agent who sees every
/// replica `running` can tell why the rail counted some as gone, and how
/// long to wait before the same fault is let through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlingKill {
    /// The kill's fault id on the node that holds it.
    pub fault_id: u64,
    /// The node that holds the kill, when the fault list said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The instance the kill named (`--instance`); `None` for a kill of a
    /// count of replicas, where the node picked which.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// The replicas it counts as out; `None` for a kill of every replica.
    pub replicas: Option<u32>,
    /// Whole seconds since the kill, rounded down.
    pub ago_secs: u64,
    /// Whole seconds until it settles and stops counting, rounded up.
    pub settles_in_secs: u64,
}

impl SettlingKill {
    /// The settling kill a fault list entry describes, or `None` when the
    /// entry isn't a kill.
    ///
    /// A kill is listed for [`KILL_SETTLE`] from the moment it's sent, so
    /// its age is what's left of that window. `remaining_secs` is rounded
    /// down, so the true time left is under one second more: the wait is
    /// rounded up to it, which never sends anyone back too early.
    pub fn from_summary(fault: &FaultSummary) -> Option<Self> {
        let FaultType::Kill { count } = fault.kind else {
            return None;
        };
        let settles_in_secs = fault.remaining_secs.saturating_add(1);
        Some(SettlingKill {
            fault_id: fault.id,
            node: fault.node.clone(),
            instance: fault.target_instance.clone(),
            replicas: (count > 0).then_some(count),
            ago_secs: KILL_SETTLE.as_secs().saturating_sub(settles_in_secs),
            settles_in_secs,
        })
    }
}

impl fmt::Display for SettlingKill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match (&self.instance, self.replicas) {
            (Some(instance), _) => instance.clone(),
            (None, None) => "every replica".to_string(),
            (None, Some(1)) => "1 replica".to_string(),
            (None, Some(count)) => format!("{count} replicas"),
        };
        let counted = match self.replicas {
            None => "every replica".to_string(),
            Some(1) => "1 replica".to_string(),
            Some(count) => format!("{count} replicas"),
        };
        write!(f, "fault {} killed {what}", self.fault_id)?;
        if let Some(node) = &self.node {
            write!(f, " on {node}")?;
        }
        write!(
            f,
            " {}s ago and counts {counted} as out until it settles in {}s",
            self.ago_secs, self.settles_in_secs
        )
    }
}

impl FaultRule {
    /// Create a new fault rule with the given parameters.
    pub fn new(
        id: FaultId,
        fault_type: FaultType,
        target_service: String,
        duration: Duration,
        injected_by: String,
    ) -> Self {
        let now_ns = monotonic_now_ns();
        // Cap the TTL and use a saturating add (O17): every fault must expire,
        // so an absurd or overflowing duration is clamped to a hard ceiling
        // rather than truncating via `as u64` or wrapping past `now`.
        let duration_ns = (duration.as_nanos().min(MAX_FAULT_DURATION_NS as u128)) as u64;
        Self {
            id,
            fault_type,
            target_service,
            namespace: None,
            target_instance: None,
            workload: WorkloadKind::App,
            task_index: None,
            target_node: None,
            activated_at_ns: now_ns,
            started_at_unix_secs: unix_now_secs(),
            expires_at_ns: now_ns.saturating_add(duration_ns),
            duration_ns,
            injected_by,
            author: None,
            reason: None,
            injection: None,
            reversal: FaultReversal::None,
        }
    }

    /// Whether an instance in `namespace` is in scope for this fault.
    ///
    /// A fault matches only its own namespace, so a fault on `web` in
    /// `team-a` never touches `team-b`'s `web`. A fault with no namespace
    /// (a node fault) matches no workload at all.
    pub fn matches_namespace(&self, namespace: &str) -> bool {
        self.namespace.as_deref() == Some(namespace)
    }

    /// How long until this fault expires (zero if already expired).
    pub fn remaining(&self) -> Duration {
        let now = monotonic_now_ns();
        if now >= self.expires_at_ns {
            Duration::ZERO
        } else {
            Duration::from_nanos(self.expires_at_ns - now)
        }
    }

    /// Whether this fault has expired.
    pub fn is_expired(&self) -> bool {
        monotonic_now_ns() >= self.expires_at_ns
    }
}

/// The wall clock in Unix seconds; zero if the clock reads before 1970.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Current monotonic clock in nanoseconds.
///
/// On Linux this reads `CLOCK_MONOTONIC` (nanoseconds since boot) so the
/// fault `expires_ns` we write into the eBPF maps agree with what the
/// programs compare against — the kernel side uses `bpf_ktime_get_ns()`,
/// which is the same clock. A process-relative `Instant` epoch (as used
/// before) is billions of ns smaller, so faults would never expire in the
/// kernel. Off Linux there is no eBPF data path, so the `Instant` epoch is
/// fine — it only needs to be internally consistent for the registry.
pub fn monotonic_now_ns() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, properly-aligned `timespec`; the kernel
        // only writes into it and returns 0 on success. CLOCK_MONOTONIC is
        // always available on Linux.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        if rc == 0 {
            return (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
        }
        // Fall through to the Instant epoch on the (near-impossible) error.
    }

    use std::sync::OnceLock;
    use std::time::Instant;

    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_nanos() as u64
}

// ---------------------------------------------------------------------------
// FaultAuthor
// ---------------------------------------------------------------------------

/// An agent token's fault when it asks for no duration (#2845).
pub const AGENT_FAULT_DEFAULT_DURATION: Duration = Duration::from_secs(5 * 60);

/// The longest fault an agent token may inject (#2845). A longer request is
/// refused, not shortened.
pub const AGENT_FAULT_MAX_DURATION: Duration = Duration::from_secs(15 * 60);

/// Who a fault's credential belongs to (#2845): a person's token or an
/// agent's, and for an agent's, the person who minted it. Revoking an agent
/// token clears the faults it injected, found by its name and this kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaultAuthor {
    /// `human` or `agent`.
    pub kind: crate::sesame::types::TokenKind,
    /// The token name of the person who minted the agent token; `None` for
    /// a person's own fault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sponsor: Option<String>,
}

impl FaultAuthor {
    /// Whether an agent's token injected the fault.
    pub fn is_agent(&self) -> bool {
        self.kind == crate::sesame::types::TokenKind::Agent
    }
}

// ---------------------------------------------------------------------------
// FaultRequest
// ---------------------------------------------------------------------------

/// A fault injection request, sent from the CLI/API to the agent.
///
/// The agent assigns an ID and converts this into a `FaultRule`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaultRequest {
    /// What kind of fault to inject.
    pub fault_type: FaultType,
    /// Target service name.
    pub target_service: String,
    /// Namespace of the target service. `None` on node-targeted faults, which
    /// have no service. The workload-fault API fills in `default` when a
    /// caller omits it and enforces the caller's token scope against it, so a
    /// scoped Deployer cannot fault another tenant's same-named service. The
    /// agent refuses a workload fault that reaches it without one.
    pub namespace: Option<String>,
    /// Optional: target a specific instance. For a job or task array this
    /// may be a task index, which the API moves into `task_index`.
    pub target_instance: Option<String>,
    /// What kind of workload the target is. The API sets it from live
    /// evidence and ignores what a caller sent.
    #[serde(default)]
    pub workload: WorkloadKind,
    /// Optional: the one task of a job or task array to target.
    #[serde(default)]
    pub task_index: Option<u32>,
    /// Optional: restrict to a specific node.
    pub target_node: Option<String>,
    /// Fault duration.
    pub duration: Duration,
    /// Who is injecting this fault.
    pub injected_by: String,
    /// What kind of credential injected it, and for an agent's the person
    /// who minted it (#2845). Set by the API from the caller's credential,
    /// never from the body; `None` for a fault no credential sent.
    #[serde(default)]
    pub author: Option<FaultAuthor>,
    /// Human-readable reason.
    pub reason: Option<String>,
    /// Allow targeting the cluster leader.
    #[serde(default)]
    pub include_leader: bool,
    /// Override the >50% node safety check.
    #[serde(default)]
    pub override_safety: bool,
    /// Explicit operator acknowledgement for destructive server operations.
    ///
    /// This records consent only. Authentication, role and server policy still
    /// decide whether the operation is allowed.
    #[serde(default)]
    pub acknowledged: bool,
}

// ---------------------------------------------------------------------------
// Safety types
// ---------------------------------------------------------------------------

/// Result of evaluating safety rails before approving a fault.
#[derive(Debug, Clone)]
pub struct SafetyCheck {
    /// Whether the fault passed all safety checks.
    pub approved: bool,
    /// If not approved, which safety rail was violated.
    pub violation: Option<SafetyViolation>,
    /// Current cluster state relevant to the check.
    pub context: SafetyContext,
}

/// Which safety rail was violated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafetyViolation {
    /// Fault would break Raft quorum.
    QuorumRisk {
        /// How many council nodes already have faults.
        current_affected: u32,
        /// Maximum allowed: `(council_size - 1) / 2`.
        max_allowed: u32,
    },

    /// Fault would kill all replicas of a service.
    ReplicaMinimum {
        service: String,
        current_replicas: u32,
        /// How many would survive after the fault.
        surviving: u32,
        /// The recent kills the rail counted as taking replicas out, which
        /// may still read `running` (#2833). Empty when none did.
        settling: Vec<SettlingKill>,
    },

    /// Fault targets the cluster leader without --include-leader.
    LeaderTargeted,

    /// Fault affects more than 50% of nodes without --override-safety.
    NodePercentageExceeded {
        affected_nodes: u32,
        total_nodes: u32,
    },
}

impl SafetyViolation {
    /// How long until every recent kill a replica-minimum refusal counted
    /// has settled, when that's what stands in the way: the same fault may
    /// pass then. `None` for any other refusal, or one no kill contributed
    /// to, where waiting changes nothing.
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::ReplicaMinimum { settling, .. } => {
                settling.iter().map(|kill| kill.settles_in_secs).max()
            }
            _ => None,
        }
    }
}

impl fmt::Display for SafetyViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuorumRisk {
                current_affected,
                max_allowed,
            } => write!(
                f,
                "quorum risk: {current_affected} council nodes already affected, max allowed is {max_allowed}"
            ),
            Self::ReplicaMinimum {
                service,
                current_replicas,
                surviving,
                settling,
            } => {
                write!(
                    f,
                    "replica minimum: {service} has {current_replicas} replicas, only {surviving} would survive"
                )?;
                for kill in settling {
                    write!(f, "; {kill}")?;
                }
                if let Some(wait) = self.retry_after_secs() {
                    write!(f, "; retry in {wait}s, once the recent kills have settled")?;
                }
                Ok(())
            }
            Self::LeaderTargeted => {
                write!(f, "fault targets the cluster leader (use --include-leader)")
            }
            Self::NodePercentageExceeded {
                affected_nodes,
                total_nodes,
            } => write!(
                f,
                "affects {affected_nodes}/{total_nodes} nodes (>50%, use --override-safety)"
            ),
        }
    }
}

/// Cluster state used by safety rail evaluation.
#[derive(Debug, Clone)]
pub struct SafetyContext {
    /// Number of council (Raft voter) nodes.
    pub council_size: u32,
    /// How many council nodes currently have active faults.
    pub council_nodes_with_active_faults: u32,
    /// Node ID of the current cluster leader.
    pub leader_node_id: String,
    /// Total number of nodes in the cluster.
    pub total_nodes: u32,
    /// How many nodes currently have active faults.
    pub nodes_with_active_faults: u32,
    /// Number of replicas of the target service.
    pub target_service_replicas: u32,
    /// How many replicas of the target service already have active faults.
    pub target_service_faulted_replicas: u32,
    /// What kind of workload the target is. Only apps meet the
    /// replica-minimum rail.
    pub workload: WorkloadKind,
    /// The recent kills among `target_service_faulted_replicas`, which a
    /// replica-minimum refusal names (#2833).
    pub settling_kills: Vec<SettlingKill>,
}

/// Cluster-wide replica counts for a workload fault's target service.
///
/// The API gathers these from every node's live status and fault list, so the
/// replica-minimum rail judges the whole service. Without them an agent only
/// sees its own replicas and would refuse to kill the one copy it holds even
/// when two more run elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaEvidence {
    /// Running replicas of the target service across the cluster.
    pub replicas: u32,
    /// Active faults against the target service across the cluster.
    pub faulted_replicas: u32,
}

// ---------------------------------------------------------------------------
// ScriptedScenario
// ---------------------------------------------------------------------------

/// A scripted multi-step chaos scenario, parsed from TOML.
///
/// Unknown keys are refused, so a misspelt field fails the whole file
/// before any step runs instead of being quietly ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptedScenario {
    /// Human-readable scenario name.
    pub name: String,
    /// Ordered list of fault steps.
    #[serde(rename = "step")]
    pub steps: Vec<ScenarioStep>,
}

/// One step in a scripted scenario.
///
/// The optional scope fields carry what the matching `relish fault` flags
/// do; a field a fault type can't use is refused when the scenario loads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioStep {
    /// Human-readable description of what this step tests.
    pub description: String,
    /// Fault type string as used in the CLI (e.g. "delay", "drop", "memory").
    pub fault: String,
    /// Target service name.
    pub target: String,
    /// Fault value (e.g. "200ms", "10%", "90%", "nxdomain"). `kill` and
    /// `pause` take none.
    #[serde(default)]
    pub value: String,
    /// Optional jitter (e.g. "50ms").
    pub jitter: Option<String>,
    /// How long this fault should remain active.
    pub duration: Option<String>,
    /// Delay before activating this step, relative to scenario start.
    pub start_after: Option<String>,
    /// Namespace of the target service (`--namespace`); the server's
    /// `default` when absent.
    pub namespace: Option<String>,
    /// Source app for a `delay` or `partition` (`--from`): only its calls to
    /// the target are faulted. Without it, every caller is.
    pub from: Option<String>,
    /// How many replicas a `kill` takes (`--count`); one when absent.
    pub count: Option<u32>,
    /// One instance id to scope the fault to (`--instance`).
    pub instance: Option<String>,
}

// ---------------------------------------------------------------------------
// Wire types for the fault API
// ---------------------------------------------------------------------------

/// Summary of an active fault, returned by the list/status API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultSummary {
    /// Fault ID.
    pub id: u64,
    /// The fault's type as text, for people. Code reads `kind`.
    pub fault_type: String,
    /// The fault's type as data. The replica rail, `relish wtf` and
    /// `relish agent` read what a fault does from this, never from
    /// `fault_type`'s words, which are free to change (#2353).
    pub kind: FaultType,
    /// Target service.
    pub target_service: String,
    /// Namespace of the target service; `None` for a node fault, which
    /// targets no workload. Scoped callers see only their own namespaces'
    /// faults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Target instance, if scoped.
    pub target_instance: Option<String>,
    /// Target task index, for a fault scoped to one task of a job or array.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_index: Option<u32>,
    /// Target node, for routed node faults.
    pub target_node: Option<String>,
    /// Seconds remaining before auto-expiry.
    pub remaining_secs: u64,
    /// When the fault started, in Unix seconds. Read from the fault's own
    /// record, so it's there however long ago the `fault.injected` event
    /// left the events ring. `None` from a node that doesn't report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_unix_secs: Option<u64>,
    /// How long the fault was asked to run, in seconds (after the 24-hour
    /// cap). Zero for a kill, which is instantaneous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    /// Why it was injected: the `--reason`, or a scenario step's
    /// description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who injected it.
    pub injected_by: String,
    /// The kind of credential that injected it, and an agent's sponsor
    /// (#2845). `None` for a fault no credential sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<FaultAuthor>,
    /// Node that holds the fault. Set by cluster-wide listings and by a
    /// routed injection, so `relish fault clear ID` can find the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Further faults the same request created on other nodes. A workload
    /// fault whose targets span several nodes becomes one fault per owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed: Vec<FaultSummary>,
    /// The injection this fault is a copy of; `None` for an injection's
    /// first copy and for a fault on one node only (#2876).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injection: Option<InjectionId>,
    /// Every node the injection is on, sorted. Set by a cluster-wide
    /// listing, which shows one row per injection, and by an injection's
    /// answer (#2876).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<String>,
}

impl FaultSummary {
    /// The injection this fault belongs to, for a fault held by `node`:
    /// its stamp, or the fault itself when it's the first copy.
    pub fn injection_on(&self, node: &str) -> InjectionId {
        self.injection.clone().unwrap_or_else(|| InjectionId {
            node: node.to_string(),
            id: self.id,
        })
    }
}

/// Fold the copies of each injection into one row (#2876).
///
/// Every fault must carry the `node` that holds it, as a cluster-wide
/// listing tags them. The row is the injection's first copy when it's
/// there (any copy otherwise: clearing a copy clears them all), with
/// `nodes` naming every node that holds one. Rows keep the order of their
/// first copy in `faults`.
pub fn group_injections(faults: Vec<FaultSummary>) -> Vec<FaultSummary> {
    let mut rows: Vec<(InjectionId, FaultSummary)> = Vec::new();
    for fault in faults {
        let node = fault.node.clone().unwrap_or_default();
        let key = fault.injection_on(&node);
        match rows.iter_mut().find(|(seen, _)| *seen == key) {
            Some((_, row)) => {
                row.nodes.push(node);
                // The first copy, when it turns up, speaks for the rest.
                if fault.injection.is_none() && row.injection.is_some() {
                    let nodes = std::mem::take(&mut row.nodes);
                    *row = FaultSummary { nodes, ..fault };
                }
            }
            None => rows.push((
                key,
                FaultSummary {
                    nodes: vec![node],
                    ..fault
                },
            )),
        }
    }
    rows.into_iter()
        .map(|(_, mut row)| {
            row.nodes.sort();
            row.nodes.dedup();
            row.nodes.retain(|node| !node.is_empty());
            row
        })
        .collect()
}

impl From<&FaultRule> for FaultSummary {
    fn from(rule: &FaultRule) -> Self {
        Self {
            id: rule.id.0,
            fault_type: rule.fault_type.to_string(),
            kind: rule.fault_type.clone(),
            target_service: rule.target_service.clone(),
            namespace: rule.namespace.clone(),
            target_instance: rule.target_instance.clone(),
            task_index: rule.task_index,
            target_node: rule.target_node.clone(),
            remaining_secs: rule.remaining().as_secs(),
            started_at_unix_secs: (rule.started_at_unix_secs > 0)
                .then_some(rule.started_at_unix_secs),
            duration_secs: Some(Duration::from_nanos(rule.duration_ns).as_secs()),
            reason: rule.reason.clone(),
            injected_by: rule.injected_by.clone(),
            author: rule.author.clone(),
            node: None,
            routed: Vec::new(),
            injection: rule.injection.clone(),
            nodes: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(id: u64, node: &str, injection: Option<(&str, u64)>) -> FaultSummary {
        let mut rule = FaultRule::new(
            FaultId(id),
            FaultType::DnsNxdomain,
            "db".to_string(),
            Duration::from_secs(60),
            "alice".to_string(),
        );
        rule.injection = injection.map(|(node, id)| InjectionId {
            node: node.to_string(),
            id,
        });
        FaultSummary {
            node: Some(node.to_string()),
            ..FaultSummary::from(&rule)
        }
    }

    /// #2876: the copies of one injection on three nodes are one row, under
    /// the first copy's id, naming every node; other faults stay rows of
    /// their own, even when their ids collide.
    #[test]
    fn copies_of_one_injection_are_one_row_with_every_node() {
        let rows = group_injections(vec![
            copy(4, "node-2", Some(("node-1", 7))),
            copy(7, "node-1", None),
            copy(2, "node-3", Some(("node-1", 7))),
            copy(4, "node-1", None),
        ]);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!((rows[0].id, rows[0].node.as_deref()), (7, Some("node-1")));
        assert_eq!(rows[0].injection, None, "the first copy speaks for it");
        assert_eq!(rows[0].nodes, vec!["node-1", "node-2", "node-3"]);
        assert_eq!(
            (rows[1].id, rows[1].nodes.clone()),
            (4, vec!["node-1".to_string()])
        );
    }

    /// A row whose first copy is gone still names the rest: clearing the
    /// copy it shows clears them all.
    #[test]
    fn an_injection_without_its_first_copy_is_still_one_row() {
        let rows = group_injections(vec![
            copy(4, "node-2", Some(("node-1", 7))),
            copy(2, "node-3", Some(("node-1", 7))),
        ]);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].id, rows[0].node.as_deref()), (4, Some("node-2")));
        assert_eq!(rows[0].nodes, vec!["node-2", "node-3"]);
    }

    #[test]
    fn a_fault_records_its_start_duration_and_reason() {
        let before = unix_now_secs();
        let mut rule = FaultRule::new(
            FaultId(7),
            FaultType::DnsNxdomain,
            "web".to_string(),
            Duration::from_secs(1800),
            "alice".to_string(),
        );
        rule.namespace = Some("shop".to_string());
        rule.reason = Some("game day: checkout without DNS".to_string());
        let after = unix_now_secs();

        let summary = FaultSummary::from(&rule);
        let started = summary.started_at_unix_secs.expect("a start time");
        assert!((before..=after).contains(&started), "{started}");
        assert_eq!(summary.duration_secs, Some(1800));
        assert_eq!(
            summary.reason.as_deref(),
            Some("game day: checkout without DNS")
        );
        assert_eq!(summary.namespace.as_deref(), Some("shop"));
    }

    #[test]
    fn a_fault_summary_from_a_node_without_the_new_fields_still_reads() {
        let summary: FaultSummary = serde_json::from_str(
            r#"{"id":1,"fault_type":"kill 1","kind":{"type":"Kill","count":1},
                "target_service":"web","target_instance":null,
                "target_node":null,"remaining_secs":3,"injected_by":"ops"}"#,
        )
        .unwrap();
        assert_eq!(summary.started_at_unix_secs, None);
        assert_eq!(summary.duration_secs, None);
        assert_eq!(summary.reason, None);
    }

    #[test]
    fn a_fault_reason_is_capped_in_characters() {
        assert!(check_fault_reason(None).is_ok());
        let longest = "é".repeat(MAX_FAULT_REASON_CHARS);
        assert!(check_fault_reason(Some(&longest)).is_ok());
        let error = check_fault_reason(Some(&format!("{longest}x"))).unwrap_err();
        assert!(error.contains("at most 256 characters"), "{error}");
    }

    #[test]
    fn fault_id_display() {
        assert_eq!(FaultId(42).to_string(), "fault-42");
    }

    #[test]
    fn matches_namespace_confines_a_fault_to_its_own_namespace() {
        let mut rule = FaultRule::new(
            FaultId(1),
            FaultType::Pause,
            "web".to_string(),
            Duration::from_secs(1),
            "tester".to_string(),
        );
        // No namespace (a node fault) matches no workload.
        assert!(!rule.matches_namespace("team-a"));
        assert!(!rule.matches_namespace("default"));
        rule.namespace = Some("team-a".to_string());
        assert!(rule.matches_namespace("team-a"));
        assert!(!rule.matches_namespace("team-b"));
    }

    #[test]
    fn fault_type_delay_display() {
        let ft = FaultType::Delay {
            delay_ns: 200_000_000,
            jitter_ns: 0,
            source_app: None,
        };
        assert_eq!(ft.to_string(), "delay 200ms");
    }

    #[test]
    fn fault_type_delay_with_jitter_display() {
        let ft = FaultType::Delay {
            delay_ns: 200_000_000,
            jitter_ns: 50_000_000,
            source_app: None,
        };
        assert_eq!(ft.to_string(), "delay 200ms +/-50ms");
    }

    #[test]
    fn fault_type_drop_display() {
        let ft = FaultType::Drop { probability: 10 };
        assert_eq!(ft.to_string(), "drop 10%");
    }

    #[test]
    fn fault_type_dns_nxdomain_display() {
        assert_eq!(FaultType::DnsNxdomain.to_string(), "dns nxdomain");
    }

    #[test]
    fn fault_type_partition_display() {
        let ft = FaultType::Partition {
            source_app: Some("web".into()),
        };
        assert_eq!(ft.to_string(), "partition from web");
    }

    #[test]
    fn fault_type_kill_display() {
        let ft = FaultType::Kill { count: 2 };
        assert_eq!(ft.to_string(), "kill 2");
        let ft_all = FaultType::Kill { count: 0 };
        assert_eq!(ft_all.to_string(), "kill (all)");
    }

    /// The parser reads megabits (`1mbps` = 125_000 bytes/s), so Display must
    /// invert that — not divide by 1024². Previously `1mbps` echoed `0mbps`.
    #[test]
    fn bandwidth_display_round_trips_megabits() {
        let one_mbps = FaultType::Bandwidth {
            bytes_per_sec: 125_000,
        };
        assert_eq!(one_mbps.to_string(), "bandwidth 1mbps");
        let ten_mbps = FaultType::DiskIoThrottle {
            bytes_per_sec: 1_250_000,
            write_only: false,
        };
        assert_eq!(ten_mbps.to_string(), "disk-io 10mbps");
    }

    #[test]
    fn fault_type_requires_ebpf() {
        assert!(
            !FaultType::Delay {
                delay_ns: 1,
                jitter_ns: 0,
                source_app: None
            }
            .requires_ebpf()
        );
        assert!(FaultType::Drop { probability: 10 }.requires_ebpf());
        // DnsNxdomain acts in the userspace resolver, not the kernel.
        assert!(!FaultType::DnsNxdomain.requires_ebpf());
        assert!(!FaultType::Kill { count: 1 }.requires_ebpf());
        assert!(!FaultType::Pause.requires_ebpf());
        assert!(!FaultType::NodeDrain.requires_ebpf());
    }

    #[test]
    fn fault_type_requires_cgroups() {
        assert!(
            FaultType::CpuStress {
                percentage: 50,
                cores: None
            }
            .requires_cgroups()
        );
        assert!(FaultType::MemoryPressure { percentage: 90 }.requires_cgroups());
        assert!(
            FaultType::DiskIoThrottle {
                bytes_per_sec: 1024,
                write_only: false
            }
            .requires_cgroups()
        );
        assert!(!FaultType::Kill { count: 1 }.requires_cgroups());
        assert!(
            !FaultType::Delay {
                delay_ns: 1,
                jitter_ns: 0,
                source_app: None
            }
            .requires_cgroups()
        );
    }

    #[test]
    fn pressure_routes_to_a_node_but_clear_is_not_node_state_mutation() {
        let pressure = FaultType::NodePressure {
            cpu_percentage: 80,
            memory_percentage: 90,
        };
        assert!(pressure.is_node_targeted());
        assert!(!pressure.is_node_operation());
        assert!(FaultType::NodeDrain.is_node_targeted());
        assert!(FaultType::NodeDrain.is_node_operation());
        let partition = FaultType::CouncilPartition {
            peers: vec!["node-2".into()],
        };
        assert!(partition.is_node_targeted());
        assert!(partition.is_node_operation());
    }

    #[test]
    fn fault_type_serialization_round_trip() {
        let types = vec![
            FaultType::Delay {
                delay_ns: 200_000_000,
                jitter_ns: 50_000_000,
                source_app: None,
            },
            FaultType::Drop { probability: 10 },
            FaultType::DnsNxdomain,
            FaultType::Partition {
                source_app: Some("web".into()),
            },
            FaultType::CouncilPartition {
                peers: vec!["node-2".into(), "node-3".into()],
            },
            FaultType::Bandwidth {
                bytes_per_sec: 1_000_000,
            },
            FaultType::CpuStress {
                percentage: 50,
                cores: Some(2),
            },
            FaultType::MemoryPressure { percentage: 90 },
            FaultType::DiskIoThrottle {
                bytes_per_sec: 10_000_000,
                write_only: true,
            },
            FaultType::Kill { count: 3 },
            FaultType::Pause,
            FaultType::Resume,
            FaultType::NodeDrain,
            FaultType::NodeKill {
                kill_containers: true,
            },
            FaultType::NodePressure {
                cpu_percentage: 80,
                memory_percentage: 90,
            },
        ];
        for ft in &types {
            let json = serde_json::to_string(ft).unwrap();
            let back: FaultType = serde_json::from_str(&json).unwrap();
            assert_eq!(*ft, back, "round-trip failed for: {json}");
        }
    }

    #[test]
    fn fault_rule_new_sets_timing() {
        let rule = FaultRule::new(
            FaultId(1),
            FaultType::Pause,
            "redis".into(),
            Duration::from_secs(30),
            "alice".into(),
        );
        assert_eq!(rule.id, FaultId(1));
        assert_eq!(rule.target_service, "redis");
        assert_eq!(rule.duration_ns, 30_000_000_000);
        assert!(rule.expires_at_ns > rule.activated_at_ns);
        assert_eq!(rule.expires_at_ns - rule.activated_at_ns, 30_000_000_000);
    }

    #[test]
    fn fault_rule_remaining_decreases() {
        let rule = FaultRule::new(
            FaultId(1),
            FaultType::Pause,
            "redis".into(),
            Duration::from_secs(60),
            "alice".into(),
        );
        let remaining = rule.remaining();
        // Should be close to 60s (within 1s tolerance for test execution time)
        assert!(remaining.as_secs() >= 59);
        assert!(!rule.is_expired());
    }

    #[test]
    fn fault_rule_expired_when_past_deadline() {
        let mut rule = FaultRule::new(
            FaultId(1),
            FaultType::Pause,
            "redis".into(),
            Duration::from_secs(0),
            "alice".into(),
        );
        // Force expiry in the past
        rule.expires_at_ns = 0;
        assert!(rule.is_expired());
        assert_eq!(rule.remaining(), Duration::ZERO);
    }

    /// The configurable `max_duration` sits above the hard 24h ceiling: even a
    /// fault that slips past config with an absurd duration still can't outlive
    /// a day, because `FaultRule::new` clamps it.
    #[test]
    fn max_duration_is_clamped_to_the_hard_ceiling() {
        let rule = FaultRule::new(
            FaultId(1),
            FaultType::Pause,
            "redis".into(),
            Duration::from_secs(48 * 3600),
            "alice".into(),
        );
        assert_eq!(rule.duration_ns, MAX_FAULT_DURATION_NS);
    }

    #[test]
    fn kill_and_resume_are_instantaneous() {
        assert!(FaultType::Kill { count: 1 }.is_instantaneous());
        assert!(FaultType::Resume.is_instantaneous());
        assert!(!FaultType::Pause.is_instantaneous());
        assert!(!FaultType::DnsNxdomain.is_instantaneous());
    }

    #[test]
    fn fault_summary_from_rule() {
        let rule = FaultRule::new(
            FaultId(7),
            FaultType::Drop { probability: 25 },
            "api".into(),
            Duration::from_secs(120),
            "bob".into(),
        );
        let summary = FaultSummary::from(&rule);
        assert_eq!(summary.id, 7);
        assert_eq!(summary.fault_type, "drop 25%");
        assert_eq!(summary.target_service, "api");
        assert_eq!(summary.injected_by, "bob");
        assert!(summary.remaining_secs >= 119);
    }

    #[test]
    fn safety_violation_display() {
        let v = SafetyViolation::QuorumRisk {
            current_affected: 2,
            max_allowed: 1,
        };
        assert!(v.to_string().contains("quorum risk"));

        let v = SafetyViolation::ReplicaMinimum {
            service: "web".into(),
            current_replicas: 3,
            surviving: 0,
            settling: Vec::new(),
        };
        assert!(v.to_string().contains("replica minimum"));
        assert!(v.to_string().contains("web"));

        let v = SafetyViolation::LeaderTargeted;
        assert!(v.to_string().contains("leader"));

        let v = SafetyViolation::NodePercentageExceeded {
            affected_nodes: 4,
            total_nodes: 6,
        };
        assert!(v.to_string().contains("4/6"));
    }

    fn listed_kill(fault_type: FaultType, remaining_secs: u64) -> FaultSummary {
        FaultSummary {
            author: None,
            id: 3,
            fault_type: fault_type.to_string(),
            kind: fault_type,
            target_service: "gym-api".into(),
            namespace: Some("default".into()),
            target_instance: None,
            task_index: None,
            target_node: Some("node-1".into()),
            remaining_secs,
            injected_by: "operator".into(),
            node: Some("node-1".into()),
            routed: Vec::new(),
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injection: None,
            nodes: Vec::new(),
        }
    }

    #[test]
    fn a_listed_kill_settles_in_what_is_left_of_its_window_rounded_up() {
        let kill =
            SettlingKill::from_summary(&listed_kill(FaultType::Kill { count: 1 }, 5)).unwrap();
        assert_eq!(kill.fault_id, 3);
        assert_eq!(kill.node.as_deref(), Some("node-1"));
        assert_eq!(kill.replicas, Some(1));
        assert_eq!(kill.settles_in_secs, 6);
        assert_eq!(kill.ago_secs, 4);

        let all =
            SettlingKill::from_summary(&listed_kill(FaultType::Kill { count: 0 }, 0)).unwrap();
        assert_eq!(all.replicas, None);
        assert_eq!(all.settles_in_secs, 1);
        assert_eq!(all.ago_secs, 9);
    }

    #[test]
    fn only_a_kill_is_a_settling_kill() {
        for listed in [
            FaultType::Pause,
            FaultType::Delay {
                delay_ns: 200_000_000,
                jitter_ns: 0,
                source_app: None,
            },
            FaultType::CpuStress {
                percentage: 50,
                cores: None,
            },
        ] {
            assert_eq!(SettlingKill::from_summary(&listed_kill(listed, 5)), None);
        }
    }

    /// #2353: a settling kill is read from the fault's type as data, so a
    /// kill whose display text says something else is still one, and text
    /// that reads like a kill on another fault isn't.
    #[test]
    fn a_settling_kill_is_read_from_the_kind_not_the_text() {
        let mut reworded = listed_kill(FaultType::Kill { count: 2 }, 5);
        reworded.fault_type = "SIGKILL x2".to_string();
        let kill = SettlingKill::from_summary(&reworded).unwrap();
        assert_eq!(kill.replicas, Some(2));

        let mut lying = listed_kill(FaultType::Resume, 5);
        lying.fault_type = "kill 1".to_string();
        assert_eq!(SettlingKill::from_summary(&lying), None);
    }

    /// Only a pause and a kill take replicas out of service; every other
    /// fault type counts none (#2353). The function names every variant, so
    /// a new one is a compile error there until it's decided; this pins the
    /// decisions already made.
    #[test]
    fn only_a_pause_and_a_kill_take_replicas_out_of_service() {
        let cases = [
            (FaultType::Pause, 1),
            (FaultType::Kill { count: 3 }, 3),
            (FaultType::Kill { count: 0 }, KILL_ALL_REPLICAS),
            (
                FaultType::Delay {
                    delay_ns: 1,
                    jitter_ns: 0,
                    source_app: None,
                },
                0,
            ),
            (FaultType::Drop { probability: 100 }, 0),
            (FaultType::DnsNxdomain, 0),
            (FaultType::Partition { source_app: None }, 0),
            (
                FaultType::CouncilPartition {
                    peers: vec!["node-2".to_string()],
                },
                0,
            ),
            (FaultType::Bandwidth { bytes_per_sec: 1 }, 0),
            (
                FaultType::CpuStress {
                    percentage: 100,
                    cores: None,
                },
                0,
            ),
            (FaultType::MemoryPressure { percentage: 100 }, 0),
            (
                FaultType::DiskIoThrottle {
                    bytes_per_sec: 1,
                    write_only: false,
                },
                0,
            ),
            (FaultType::Resume, 0),
            (FaultType::NodeDrain, 0),
            (
                FaultType::NodeKill {
                    kill_containers: true,
                },
                0,
            ),
            (
                FaultType::NodePressure {
                    cpu_percentage: 50,
                    memory_percentage: 50,
                },
                0,
            ),
        ];
        for (fault, out) in cases {
            assert_eq!(replicas_out_of_service(&fault), out, "{fault:?}");
        }
    }

    /// The fault's type crosses the wire as data, tagged like a
    /// `FaultType` everywhere else, and a listed fault without it is
    /// refused rather than read as "nothing out of service" (#2353).
    #[test]
    fn a_fault_summary_carries_its_type_as_data_on_the_wire() {
        let json = serde_json::to_value(listed_kill(FaultType::Kill { count: 2 }, 5)).unwrap();
        assert_eq!(
            json["kind"],
            serde_json::json!({"type": "Kill", "count": 2})
        );
        assert_eq!(json["fault_type"], "kill 2");

        let back: FaultSummary = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.kind, FaultType::Kill { count: 2 });

        let mut without = json;
        without.as_object_mut().unwrap().remove("kind");
        assert!(serde_json::from_value::<FaultSummary>(without).is_err());
    }

    /// #2833: both replicas read `running`, so a bare "only 0 would
    /// survive" looked wrong. The refusal names the kill it counted, how
    /// long ago it was, and when it settles.
    #[test]
    fn a_replica_minimum_refusal_names_the_recent_kill_it_counted() {
        let mut first =
            SettlingKill::from_summary(&listed_kill(FaultType::Kill { count: 1 }, 5)).unwrap();
        first.instance = Some("default/gym-api-0".into());
        let violation = SafetyViolation::ReplicaMinimum {
            service: "gym-api".into(),
            current_replicas: 2,
            surviving: 0,
            settling: vec![first],
        };
        assert_eq!(
            violation.to_string(),
            "replica minimum: gym-api has 2 replicas, only 0 would survive; \
             fault 3 killed default/gym-api-0 on node-1 4s ago and counts 1 replica \
             as out until it settles in 6s; retry in 6s, once the recent kills have settled"
        );
        assert_eq!(violation.retry_after_secs(), Some(6));
    }

    #[test]
    fn the_retry_waits_for_the_last_kill_to_settle() {
        let violation = SafetyViolation::ReplicaMinimum {
            service: "web".into(),
            current_replicas: 3,
            surviving: 0,
            settling: vec![
                SettlingKill::from_summary(&listed_kill(FaultType::Kill { count: 1 }, 2)).unwrap(),
                SettlingKill::from_summary(&listed_kill(FaultType::Kill { count: 1 }, 8)).unwrap(),
            ],
        };
        assert_eq!(violation.retry_after_secs(), Some(9));
        let text = violation.to_string();
        assert!(text.contains("settles in 3s"), "{text}");
        assert!(text.contains("settles in 9s"), "{text}");
    }

    #[test]
    fn a_refusal_no_kill_contributed_to_has_no_wait() {
        let violation = SafetyViolation::ReplicaMinimum {
            service: "web".into(),
            current_replicas: 1,
            surviving: 0,
            settling: Vec::new(),
        };
        assert_eq!(violation.retry_after_secs(), None);
        assert_eq!(
            violation.to_string(),
            "replica minimum: web has 1 replicas, only 0 would survive"
        );
        assert_eq!(SafetyViolation::LeaderTargeted.retry_after_secs(), None);
    }

    #[test]
    fn scripted_scenario_parses_from_toml() {
        let toml_str = r#"
            name = "Payment cascade failure"

            [[step]]
            description = "Database latency spike"
            fault = "delay"
            target = "pg"
            value = "500ms"
            jitter = "200ms"
            duration = "2m"

            [[step]]
            description = "Database drops connections"
            fault = "drop"
            target = "pg"
            value = "25%"
            start_after = "2m"
            duration = "3m"
        "#;
        let scenario: ScriptedScenario = toml::from_str(toml_str).unwrap();
        assert_eq!(scenario.name, "Payment cascade failure");
        assert_eq!(scenario.steps.len(), 2);
        assert_eq!(scenario.steps[0].fault, "delay");
        assert_eq!(scenario.steps[0].jitter.as_deref(), Some("200ms"));
        assert_eq!(scenario.steps[1].start_after.as_deref(), Some("2m"));
    }

    #[test]
    fn fault_request_serialization_round_trip() {
        let req = FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type: FaultType::Delay {
                delay_ns: 200_000_000,
                jitter_ns: 0,
                source_app: None,
            },
            target_service: "redis".into(),
            namespace: None,
            target_instance: Some("redis-1".into()),
            target_node: None,
            duration: Duration::from_secs(300),
            injected_by: "alice".into(),
            reason: Some("testing latency tolerance".into()),
            include_leader: false,
            override_safety: false,
            acknowledged: true,
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: FaultRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.target_service, "redis");
        assert_eq!(back.target_instance.as_deref(), Some("redis-1"));
        assert_eq!(back.duration, Duration::from_secs(300));
        assert!(back.acknowledged);
    }

    #[test]
    fn old_fault_request_without_acknowledgement_defaults_to_false() {
        let request: FaultRequest = serde_json::from_value(serde_json::json!({
            "fault_type": { "type": "NodeDrain" },
            "target_service": "",
            "target_instance": null,
            "target_node": "node-a",
            "duration": { "secs": 30, "nanos": 0 },
            "injected_by": "old-client",
            "reason": null,
            "include_leader": false,
            "override_safety": false
        }))
        .unwrap();
        assert!(!request.acknowledged);
    }
}
