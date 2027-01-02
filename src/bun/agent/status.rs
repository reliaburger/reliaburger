//! What the agent reports: the status types the API serves, and the loop
//! methods that build them.

use super::*;

/// Result of a deploy operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyResult {
    /// Number of instances created.
    pub created: usize,
    /// Instance IDs that were created.
    pub instances: Vec<String>,
}

/// One currently deployed resource in the CLI plan's identifier format,
/// served by `GET /v1/apps` for `relish apply --dry-run` diffing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurrentResourceStatus {
    /// Plan-format identifier: "app.{name}", "job.{name}",
    /// "namespace.{name}" or "permission.{name}".
    pub resource: String,
    /// Image currently deployed, when the resource kind has one.
    pub image: Option<String>,
    /// Complete effective desired-spec evidence; absence means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The controller that owns this app (#1125), which an apply that
    /// doesn't declare it skips. Absent for anything nobody owns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// Status of a single workload instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceStatus {
    /// Instance ID.
    pub id: String,
    /// App name.
    pub app_name: String,
    /// Namespace.
    pub namespace: String,
    /// Where the instance is (#634, decision 11): `starting`, `ready` or
    /// `not-ready` for the three health phases (the runtime's `health-wait`,
    /// `running` and `unhealthy`), and the runtime's own word for the rest:
    /// `pending`, `preparing`, `initialising`, `starting`, `stopping`,
    /// `stopped` or `failed`.
    pub state: String,
    /// The runtime's own word for the state (`health-wait`, `running`,
    /// `unhealthy`, ...), for debugging. `None` in an answer from a node
    /// that doesn't report it, and for a job run's row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_state: Option<String>,
    /// Number of restarts.
    pub restart_count: u32,
    /// Allocated host port, if any.
    pub host_port: Option<u16>,
    /// Exit code of a stopped instance, when the runtime tracks it.
    /// `stopped` alone is ambiguous for jobs — a failing job passes
    /// through `stopped` between retries — so batch watchers (F1) need
    /// this to tell success from failure-in-backoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// OS process ID, if available.
    pub pid: Option<u32>,
    /// Some of the runtime's evidence for this instance (its liveness, pid
    /// or exit code) didn't arrive before the status deadline, so a `None`
    /// `pid` or `exit_code` is unknown rather than absent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runtime_unknown: bool,
    /// How old the agent loop's published snapshot was when this answer was
    /// read from it, in milliseconds. Never more than two seconds: a node
    /// whose loop hasn't published for longer fails the request instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_age_ms: Option<u64>,
    /// How long ago the node created this instance, in seconds, as of the
    /// snapshot: `relish apps` shows an app's oldest as its AGE. `None` when
    /// the source doesn't track it (a job run row).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_seconds: Option<u64>,
    /// Why a `failed` instance could not launch, such as
    /// `binary not found: /usr/local/bin/app` (#881), or how the process of
    /// one that's starting again ended, such as `exited with code 1`
    /// (#3444).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The image reference the node started this instance from, bound to
    /// its digest (`nginx:1.27@sha256:…`) when apply pinned one. `None` for
    /// a process workload, which has no image, and in an answer from a node
    /// that doesn't report it. Instances of one app can differ mid-rollout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Whether the instance's app keeps data on this node, in a managed
    /// volume or a host-path mount: the apps an OS rollout leaves on their
    /// node to wait out the reboot (#2120). `relish tui`'s node page shows
    /// it as what maintenance on the node would affect. `false` from a node
    /// that doesn't report it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub data_on_node: bool,
    /// The sidecars running beside this instance, in the order the app
    /// declares them (#1315). Empty for an app with none, and in an answer
    /// from a node that doesn't report them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sidecars: Vec<SidecarStatus>,
    /// Where the instance is in its health lifecycle (#634): `starting`,
    /// `ready` or `not-ready`, how long against the phase's bound, the
    /// check and why its last probe failed. `None` for an instance with no
    /// health check, one in a state without a phase (`stopped`, say), and
    /// in an answer from a node that doesn't report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<crate::bun::health::InstanceHealth>,
}

impl InstanceStatus {
    /// Whether the instance is ready: running and, if it has a health
    /// check, passing it, so it takes traffic (#634).
    pub fn is_ready(&self) -> bool {
        self.state == crate::bun::health::HealthPhase::Ready.word()
    }

    /// How the instance's process ended, when that's why it isn't ready:
    /// `exited with code 1` (#3444). `None` for one that's ready, one that
    /// still runs its first process and one that couldn't launch.
    pub fn exit_words(&self) -> Option<String> {
        if self.is_ready() || self.state == ContainerState::Failed.to_string() {
            return None;
        }
        // A rollout's replacement isn't restarted, so the node gives its
        // exit code and no reason.
        self.reason.clone().or_else(|| {
            self.exit_code
                .filter(|_| {
                    self.pid.is_none()
                        && self.state == crate::bun::health::HealthPhase::Starting.word()
                })
                .map(|code| crate::bun::restart::ProcessExit { code: Some(code) }.to_string())
        })
    }

    /// Whether the instance's process is up, ready or not: what `relish
    /// exec` can run in (#3001). A not-ready instance stays up, withdrawn
    /// from traffic, so an operator can get in and fix it (#634).
    /// `starting` is also the word for a process still being launched,
    /// which the node then refuses; that window is brief.
    pub fn has_live_process(&self) -> bool {
        use crate::bun::health::HealthPhase;
        [
            HealthPhase::Starting,
            HealthPhase::Ready,
            HealthPhase::NotReady,
        ]
        .iter()
        .any(|phase| self.state == phase.word())
    }
}

/// One sidecar beside an instance, as `relish apps` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarStatus {
    /// Its name in the app's `[[sidecar]]`.
    pub name: String,
    /// Its runtime identity, `{instance}__sidecar-{name}`.
    pub id: String,
    /// Where it is in its life.
    pub state: SidecarState,
    /// How many times it has restarted on its own since it last started
    /// with its instance.
    pub restart_count: u32,
    /// Why the node refused to start it again, when it did (#2335): a host
    /// path it shares with its app isn't allowed on this node any more. It
    /// stays `stopped` beside its running app until the app next restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// Where a sidecar is in its life, as the node's agent last saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidecarState {
    /// Started with its instance, which is still being prepared or started
    /// (#2336): sidecars start before their app.
    Starting,
    /// Running beside its instance.
    Running,
    /// Running, but failing its health check (#1315): restarted on its own
    /// if it stays that way for its `restart_after`.
    NotReady,
    /// It exited and is waiting out its backoff before it starts again.
    Backoff,
    /// It's being started again.
    Restarting,
    /// It isn't running: its instance isn't, or the node refused to start
    /// it again ([`SidecarStatus::refused`] says why).
    Stopped,
}

impl std::fmt::Display for SidecarState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `pad`, not `write_str`, so a table's `{:<10}` widths apply.
        f.pad(match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::NotReady => "not-ready",
            Self::Backoff => "backoff",
            Self::Restarting => "restarting",
            Self::Stopped => "stopped",
        })
    }
}

/// A workload status with the node that supplied it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterInstanceStatus {
    /// Node name, or `local` for a standalone agent.
    pub node: String,
    /// Node-local workload evidence.
    #[serde(flatten)]
    pub instance: InstanceStatus,
}

/// Status of a run-to-completion job instance, as returned by `/v1/jobs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    pub name: String,
    pub namespace: String,
    pub instance_id: String,
    pub image: String,
    pub state: String,
    pub restart_count: u32,
    pub age_seconds: u64,
}

/// Status of a single cluster node, as returned by the nodes API.
///
/// Flat, wire-friendly representation of `NodeMembership`. Uses strings
/// instead of newtypes and omits `Instant` fields (not serialisable).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeStatus {
    /// Node identifier.
    pub node_id: String,
    /// Node address (gossip endpoint).
    pub address: String,
    /// Agent API endpoint supplied by the cluster's resolved peer directory.
    /// Missing evidence must not be replaced with a guessed port by clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_address: Option<std::net::SocketAddr>,
    /// Current SWIM state: "alive", "suspect", "dead", or "left".
    pub state: String,
    /// SWIM incarnation number.
    pub incarnation: u64,
    /// Whether this node is a council (Raft voter) member.
    pub is_council: bool,
    /// Whether this node is the current Raft leader.
    pub is_leader: bool,
    /// Node labels (zone, region, etc.).
    pub labels: BTreeMap<String, String>,
    /// Whether the answering node hasn't yet heard this one say which labels
    /// it has, so the empty `labels` means "unknown" rather than "none"
    /// (#3454). Gossip passes on that a node is there before the node's own
    /// first datagram says what labels it carries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub labels_unheard: bool,
    /// When the answering node first saw this one stop being alive, Unix
    /// milliseconds; `None` while it's alive, or when the answering node
    /// doesn't know. What runs there is unknown since then (#2826).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreachable_since_unix_ms: Option<u64>,
}

impl NodeStatus {
    /// Whether gossip has given up on this node: declared it dead, or seen it
    /// leave. The listing shows such nodes so people can see them; callers
    /// that want to talk to a node, or run work on it, skip them.
    pub fn is_down(&self) -> bool {
        matches!(self.state.as_str(), "dead" | "left")
    }
}

/// Info about a single council member, as returned by the council API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouncilMemberInfo {
    /// Raft numeric node ID.
    pub raft_id: u64,
    /// Human-readable node name (maps to `NodeId`).
    pub name: String,
    /// Raft RPC address.
    pub address: String,
    /// Whether the member votes; `false` for a learner still catching up.
    #[serde(default)]
    pub voter: bool,
}

/// The part a node plays in the council, as the node itself sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilRole {
    /// Leads the council.
    Leader,
    /// A voter following the leader.
    Follower,
    /// A voter campaigning for leadership.
    Candidate,
    /// A non-voting member catching up before promotion.
    Learner,
    /// A voter of a council `relish council recover` replaced (#424). It
    /// serves no Raft and refuses writes until it is re-enrolled.
    Fenced,
    /// A restarted voter waiting for its peers' recovery epochs before it
    /// serves Raft.
    Starting,
    /// Not a council member: a worker.
    #[default]
    Worker,
}

impl CouncilRole {
    /// The lowercase name the CLI prints.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Follower => "follower",
            Self::Candidate => "candidate",
            Self::Learner => "learner",
            Self::Fenced => "fenced",
            Self::Starting => "starting",
            Self::Worker => "worker",
        }
    }
}

/// Status of the Raft council, as returned by the council API. Every field is
/// the answering node's own view: ask each node to compare them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CouncilStatus {
    /// Council member nodes.
    pub members: Vec<CouncilMemberInfo>,
    /// Current leader node name, if known.
    pub leader: Option<String>,
    /// Current Raft term.
    pub term: u64,
    /// Last applied log index.
    pub last_applied_log: Option<u64>,
    /// Number of registered apps in desired state.
    pub app_count: usize,
    /// The answering node's own role.
    #[serde(default)]
    pub role: CouncilRole,
    /// The recovery epoch the answering node holds, `None` before any
    /// council has admitted it (#424).
    #[serde(default)]
    pub recovery_epoch: Option<u64>,
    /// The epoch that fenced the answering node, when it is fenced: the
    /// newer epoch that replaced its council, or its own epoch when a split
    /// fenced it.
    #[serde(default)]
    pub fenced_by: Option<u64>,
    /// The recovery that started the answering node's epoch (#694).
    #[serde(default)]
    pub recovery_id: Option<crate::council::types::RecoveryId>,
    /// The other council's recovery id, when two recoveries landed on the
    /// answering node's epoch and it fenced itself as a split (#694).
    #[serde(default)]
    pub split_with: Option<crate::council::types::RecoveryId>,
    /// Why the answering node's last write of its recovery fence failed,
    /// while it keeps retrying (#694). A fence that isn't on disk is lost
    /// on restart.
    #[serde(default)]
    pub fence_persist_error: Option<String>,
    /// Index of the last entry in the answering node's log.
    #[serde(default)]
    pub last_log_index: Option<u64>,
    /// How many voters the council grows to, when the cluster was created
    /// with a size (`DesiredState::council_size`).
    #[serde(default)]
    pub council_size: Option<crate::council::CouncilSize>,
    /// How many permanent identity tombstones the replicated CRL holds,
    /// against their limit (#2375).
    #[serde(default)]
    pub retired_identities: Option<crate::cluster::retirement::RetiredIdentities>,
}

/// Work out a node's council role from its Raft metrics and recovery fence.
pub fn council_role(
    metrics: &openraft::RaftMetrics<u64, crate::council::types::CouncilNodeInfo>,
    fence: Option<crate::council::fence::FenceSnapshot>,
) -> CouncilRole {
    use crate::council::fence::FenceState;
    match fence.map(|fence| fence.state) {
        Some(FenceState::Fenced { .. } | FenceState::Split { .. } | FenceState::Diverged(_)) => {
            return CouncilRole::Fenced;
        }
        Some(FenceState::Probing) => return CouncilRole::Starting,
        _ => {}
    }
    let membership = metrics.membership_config.membership();
    if membership.get_node(&metrics.id).is_none() {
        return CouncilRole::Worker;
    }
    if !membership.voter_ids().any(|id| id == metrics.id) {
        return CouncilRole::Learner;
    }
    match metrics.state {
        openraft::ServerState::Leader => CouncilRole::Leader,
        openraft::ServerState::Candidate => CouncilRole::Candidate,
        openraft::ServerState::Follower | openraft::ServerState::Learner => CouncilRole::Follower,
        openraft::ServerState::Shutdown => CouncilRole::Follower,
    }
}

/// This node's own council status, from its council and Raft `metrics`.
/// Reads only local state: no quorum round trip.
pub async fn council_status(
    council: &crate::council::node::CouncilNode,
    metrics: &openraft::RaftMetrics<u64, crate::council::types::CouncilNodeInfo>,
) -> CouncilStatus {
    let (app_count, council_size, retired) = council
        .read_desired(|desired| {
            (
                desired.apps.len(),
                desired.council_size,
                desired.security_state.crl.retired_nodes.len(),
            )
        })
        .await;
    let membership = metrics.membership_config.membership();
    let leader_name = metrics
        .current_leader
        .and_then(|leader_id| membership.get_node(&leader_id))
        .map(|info| info.name.clone());
    let members = membership
        .nodes()
        .map(|(id, info)| CouncilMemberInfo {
            raft_id: *id,
            name: info.name.clone(),
            address: info.addr.to_string(),
            voter: membership.voter_ids().any(|voter| voter == *id),
        })
        .collect();
    let fence = council.recovery_fence().map(|fence| fence.snapshot());
    let fence_persist_error = council
        .recovery_fence()
        .and_then(|fence| fence.persist_failure());

    CouncilStatus {
        members,
        leader: leader_name,
        term: metrics.current_term,
        last_applied_log: metrics.last_applied.map(|l| l.index),
        app_count,
        role: council_role(metrics, fence),
        recovery_epoch: fence.and_then(|fence| fence.claimed_epoch()),
        fenced_by: fence.and_then(|fence| fence.fenced_by()),
        recovery_id: fence
            .and_then(|fence| fence.claim())
            .and_then(|claim| claim.id),
        split_with: fence.and_then(|fence| fence.split_with()),
        fence_persist_error,
        last_log_index: metrics.last_log_index,
        council_size,
        retired_identities: Some(crate::cluster::retirement::RetiredIdentities::of(retired)),
    }
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// The state this node's report gives `instance`.
    ///
    /// A rolling replacement stays `Starting` in the supervisor until its
    /// rollout finalises, which is after every old instance has drained
    /// and stopped. But it passed the rollout's health wait before its
    /// backend was published, and from then on it serves traffic. The
    /// leader builds the service catalogue from these reports and counts
    /// only a `Running` instance as a healthy backend, so a published
    /// replacement reports `Running`. Otherwise a one-replica rollout
    /// reports no healthy instance from the moment the old one starts
    /// retiring until the rollout finishes, and every other node's connect
    /// hook refuses the service meanwhile (#1353).
    pub(super) fn reported_state(
        &self,
        instance: &crate::bun::supervisor::WorkloadInstance,
    ) -> ContainerState {
        if !matches!(
            instance.state,
            ContainerState::Starting | ContainerState::HealthWait
        ) {
            return instance.state;
        }
        let service =
            crate::onion::service_id::ServiceId::new(&instance.namespace, &instance.app_name);
        let published = self.service_map.resolve(&service).is_some_and(|entry| {
            entry
                .backends
                .iter()
                .any(|backend| backend.instance_id == instance.id.0 && backend.healthy)
        });
        if published {
            ContainerState::Running
        } else {
            instance.state
        }
    }

    /// The execution each instance's state report names, kept in
    /// `reported_executions` from one report to the next.
    ///
    /// A complete inventory is the truth: it names an instance's execution
    /// only when the launch ran the instance's own spec. An ambiguous one
    /// names nothing. An inventory that wasn't read in time, or that the
    /// runtime can't give, says nothing new, so the report keeps the
    /// execution it last knew, but only while the instance still runs that
    /// launch. A restart forgets it when it begins and a stop or retirement
    /// when it takes the instance back, and whatever launches the instance
    /// again records its own (`record_launch_execution`). So a reused
    /// execution is always the running launch's (#1855).
    fn refresh_reported_executions(
        &mut self,
        inventory: ReportInventory,
    ) -> std::collections::HashMap<crate::grill::InstanceId, crate::grill::RuntimeExecution> {
        let instances = &self.supervisor.instances;
        self.reported_executions.retain(|id, _| {
            instances.get(id).is_some_and(|instance| {
                matches!(
                    instance.state,
                    ContainerState::Starting
                        | ContainerState::HealthWait
                        | ContainerState::Running
                        | ContainerState::Unhealthy
                )
            })
        });
        match inventory {
            ReportInventory::Unread => {}
            ReportInventory::Ambiguous => self.reported_executions.clear(),
            ReportInventory::Complete(launches) => {
                self.reported_executions = instances
                    .values()
                    .filter_map(|instance| {
                        let launch = launches.get(&instance.id).filter(|launch| {
                            instance
                                .oci_spec
                                .as_ref()
                                .is_some_and(|spec| launch.launched(spec))
                        })?;
                        let execution = crate::grill::RuntimeExecution {
                            instance_id: launch.instance_id.clone(),
                            generation: launch.generation.clone(),
                        };
                        Some((instance.id.clone(), execution))
                    })
                    .collect();
            }
        }
        self.reported_executions.clone()
    }

    /// Handle a snapshot request from the reporting worker.
    pub(super) async fn handle_snapshot_request(&mut self, req: CollectSnapshotRequest) {
        use crate::reporting::worker::{AgentSnapshot, InstanceSnapshot};

        // The worker gave up on this one; building it would only delay the
        // next live request by another inventory read.
        if req.response.is_closed() {
            return;
        }
        let (capabilities, enforced_instances) = self.live_egress_report_state().await;
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        let egress_affected_workloads: Vec<
            crate::reporting::types::EgressAffectedWorkload,
        > = self
            .egress_affected_workloads
            .iter()
            .map(
                |(app_name, namespace)| crate::reporting::types::EgressAffectedWorkload {
                    app_name: app_name.clone(),
                    namespace: namespace.clone(),
                },
            )
            .collect();
        #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
        let egress_affected_workloads = Vec::new();

        // The report deadline is two seconds. Bound the evidence read without
        // hiding capacity when inventory is unavailable or internally ambiguous.
        let inventory = match self
            .runtime_inventory(LOOP_RUNTIME_INVENTORY_TIMEOUT, BunError::AdoptionState)
            .await
        {
            Ok(Some(launches)) => {
                let count = launches.len();
                let by_instance: std::collections::HashMap<_, _> = launches
                    .into_iter()
                    .map(|launch| (launch.instance_id.clone(), launch))
                    .collect();
                if by_instance.len() == count {
                    ReportInventory::Complete(by_instance)
                } else {
                    ReportInventory::Ambiguous
                }
            }
            _ => ReportInventory::Unread,
        };
        let executions = self.refresh_reported_executions(inventory);
        let instances = self.supervisor.list_instances();
        // LOOP-INLINE: in-memory lock, no I/O
        let snapshot = AgentSnapshot {
            instances: instances
                .iter()
                .map(|inst| {
                    // The report carries the replica ordinal, recovered from
                    // the canonical id (e.g. "default__web-0" → 0).
                    let instance_id = crate::grill::InstanceIdentity::parse(&inst.id.0)
                        .map(|ident| ident.ordinal)
                        .unwrap_or(0);

                    // Requested resources from the deployed spec: these
                    // are the commitments the scheduler must respect.
                    let spec = self
                        .deployed_specs
                        .get(&(inst.app_name.clone(), inst.namespace.clone()));
                    let cpu_request_millicores = spec
                        .and_then(|s| s.cpu.as_ref())
                        .map(|r| r.request as u32)
                        .unwrap_or(0);
                    let memory_request_mb = spec
                        .and_then(|s| s.memory.as_ref())
                        .map(|r| (r.request / (1024 * 1024)) as u32)
                        .unwrap_or(0);
                    let gpu_request = spec.and_then(|s| s.gpu).unwrap_or(0);
                    let has_egress = spec
                        .and_then(|s| s.egress.as_ref())
                        .is_some_and(|e| !e.allow.is_empty() || !e.allow_franchise.is_empty());
                    let egress_enforcement = if !has_egress {
                        crate::reporting::types::EgressEnforcementStatus::NotRequested
                    } else if capabilities.egress.can_enforce_allowlist()
                        && enforced_instances.contains(&inst.id)
                    {
                        crate::reporting::types::EgressEnforcementStatus::Enforced
                    } else {
                        crate::reporting::types::EgressEnforcementStatus::Unenforced
                    };

                    InstanceSnapshot {
                        execution: executions.get(&inst.id).cloned(),
                        app_name: inst.app_name.clone(),
                        namespace: inst.namespace.clone(),
                        instance_id,
                        image: inst.image.clone(),
                        port: inst.host_port,
                        container_state: self.reported_state(inst),
                        consecutive_unhealthy: inst.health_counters.consecutive_unhealthy,
                        uptime: inst.created_at.elapsed(),
                        cpu_request_millicores,
                        memory_request_mb,
                        gpu_request,
                        egress_enforcement,
                    }
                })
                .collect(),
            // Terminal instances no longer hold their ports (CP6) — the
            // worker also filters them from running/capacity.
            allocated_ports: instances
                .iter()
                .filter(|i| {
                    !matches!(
                        i.state,
                        crate::grill::state::ContainerState::Stopped
                            | crate::grill::state::ContainerState::Failed
                    )
                })
                .filter_map(|i| i.host_port)
                .collect(),
            capacity_cpu_millicores: self.capacity_cpu_millicores,
            capacity_memory_mb: self.capacity_memory_mb,
            capacity_gpus: self.supervisor.schedulable_gpus(),
            capabilities,
            readiness: match &self.readiness {
                Some(readiness) => Some(readiness.snapshot().await),
                None => None,
            },
            egress_degraded: !egress_affected_workloads.is_empty(),
            egress_affected_workloads,
            job_reservations: {
                let held = self.execution_budget().job_reservations();
                crate::reporting::types::JobReservations {
                    cpu_millicores: held.cpu_millicores,
                    memory_bytes: held.memory_bytes,
                }
            },
            capacity_refusals: self
                .capacity_refusals
                .iter()
                .map(
                    |((app_name, namespace), ordinals)| crate::reporting::types::CapacityRefusal {
                        app_name: app_name.clone(),
                        namespace: namespace.clone(),
                        ordinals: ordinals.clone(),
                    },
                )
                .collect(),
            rollouts: self.converged_rollouts.clone(),
        };
        let _ = req.response.send(snapshot);
    }

    /// Get cluster node membership from gossip, or empty if single-node.
    ///
    /// Lists gossip's live members (alive and suspect), then each of `down`
    /// that gossip doesn't list any more, so a dead node shows as dead
    /// instead of disappearing.
    pub(super) fn get_cluster_nodes(&self, down: Vec<NodeStatus>) -> Vec<NodeStatus> {
        let Some(handle) = &self.cluster else {
            return Vec::new();
        };

        // Cross-reference the Raft council so the COUNCIL / LEADER columns
        // reflect actual consensus state. The gossip-level `is_council` /
        // `is_leader` flags on the membership snapshot are never set by this
        // runtime — council membership and leadership live in the Raft metrics.
        // A node is a council member if it's a current voter, and the leader if
        // it's the current Raft leader.
        let mut council_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut leader_name: Option<String> = None;
        if let Some(metrics_rx) = &handle.raft_metrics_rx {
            let metrics = metrics_rx.borrow();
            let membership = metrics.membership_config.membership();
            council_names = membership
                .voter_ids()
                .filter_map(|id| membership.get_node(&id).map(|n| n.name.clone()))
                .collect();
            leader_name = metrics
                .current_leader
                .and_then(|id| membership.get_node(&id).map(|n| n.name.clone()));
        }

        let have_metrics = handle.raft_metrics_rx.is_some();
        // Raft metrics are authoritative when the council is wired;
        // otherwise fall back to whatever the gossip snapshot reports. A
        // dead voter is still a voter, so down members get the same check.
        let roles = |name: &str, gossip_council: bool, gossip_leader: bool| {
            if have_metrics {
                (
                    council_names.contains(name),
                    leader_name.as_deref() == Some(name),
                )
            } else {
                (gossip_council, gossip_leader)
            }
        };
        let membership = handle.membership_rx.borrow();
        let mut nodes: Vec<NodeStatus> = membership
            .iter()
            .map(|m| {
                let name = m.node_id.to_string();
                let (is_council, is_leader) = roles(&name, m.is_council, m.is_leader);
                NodeStatus {
                    unreachable_since_unix_ms: None,
                    labels_unheard: m.labels.heard().is_none(),
                    node_id: name,
                    address: m.address.to_string(),
                    api_address: None,
                    state: m.state.to_string(),
                    incarnation: m.incarnation,
                    is_council,
                    is_leader,
                    labels: m.labels.heard().cloned().unwrap_or_default(),
                }
            })
            .collect();
        for mut node in down {
            if nodes.iter().any(|live| live.node_id == node.node_id) {
                continue;
            }
            (node.is_council, node.is_leader) = roles(&node.node_id, false, false);
            nodes.push(node);
        }
        nodes
    }

    /// Get Raft council status, or default if single-node/non-council.
    pub(super) async fn get_council_status(&self) -> CouncilStatus {
        let Some(handle) = &self.cluster else {
            return CouncilStatus::default();
        };
        let Some(council) = &handle.council else {
            return CouncilStatus::default();
        };
        let Some(metrics_rx) = &handle.raft_metrics_rx else {
            return CouncilStatus::default();
        };

        let metrics = metrics_rx.borrow().clone();
        // LOOP-INLINE: reads the local council state machine; no quorum round trip
        council_status(council, &metrics).await
    }

    /// Collect cluster node IPs from the gossip membership table.
    pub(super) fn collect_cluster_node_ips(&self) -> crate::firewall::rules::ClusterNodes {
        let mut nodes = crate::firewall::rules::ClusterNodes::new();

        if let Some(ref cluster) = self.cluster {
            let membership = cluster.membership_rx.borrow();
            for snapshot in membership.iter() {
                nodes.insert(snapshot.address.ip());
            }
        }

        nodes
    }

    /// What the loop knows about every instance, for a status snapshot.
    pub(super) fn status_entries(&self) -> Vec<status_snapshot::StatusEntry> {
        use status_snapshot::{EvidenceSource, StatusEntry};
        let now = Instant::now();
        let entries: Vec<_> = self
            .supervisor
            .list_instances()
            .into_iter()
            .map(|instance| {
                let evidence = if instance.is_being_created() {
                    EvidenceSource::Creating { exit_code: None }
                } else {
                    EvidenceSource::Runtime {
                        recorded_exit: None,
                        alive: matches!(
                            instance.state,
                            ContainerState::Running
                                | ContainerState::HealthWait
                                | ContainerState::Unhealthy
                        ),
                    }
                };
                StatusEntry {
                    status: InstanceStatus {
                        id: instance.id.0.clone(),
                        app_name: instance.app_name.clone(),
                        namespace: instance.namespace.clone(),
                        state: crate::bun::health::state_word(instance.state),
                        runtime_state: Some(instance.state.to_string()),
                        restart_count: instance.restart_count,
                        host_port: instance.host_port,
                        exit_code: None,
                        pid: None,
                        runtime_unknown: false,
                        status_age_ms: None,
                        age_seconds: Some(instance.created_at.elapsed().as_secs()),
                        reason: instance
                            .launch_failure
                            .clone()
                            .or_else(|| instance.exit_to_report().map(|exit| exit.to_string())),
                        image: (!instance.image.is_empty()).then(|| instance.image.clone()),
                        data_on_node: self
                            .deployed_specs
                            .get(&(instance.app_name.clone(), instance.namespace.clone()))
                            .is_some_and(crate::cluster::orchestrate::stays_through_os_rollout),
                        sidecars: self.sidecars.statuses(
                            &instance.id,
                            super::sidecars::SidecarPhase::of(instance.state),
                        ),
                        health: match (&instance.rollout_check, &instance.health_config) {
                            // A replacement its deploy still waits for: the
                            // worker probes it, so the counters say nothing.
                            (Some(check), _) if instance.state == ContainerState::Starting => {
                                Some(check.health(now))
                            }
                            (_, Some(config)) => crate::bun::health::instance_health(
                                instance.state,
                                &instance.health_counters,
                                config,
                                now,
                            ),
                            (_, None) => None,
                        },
                    },
                    evidence,
                }
            })
            .collect();
        entries
    }

    /// Publish what the loop knows now, for status readers, and return it.
    pub(super) fn publish_status(&self) -> Arc<status_snapshot::StatusSnapshot> {
        let snapshot = Arc::new(status_snapshot::StatusSnapshot::new(self.status_entries()));
        self.status_tx.send_replace(Arc::clone(&snapshot));
        snapshot
    }

    /// A reader that answers status requests from the snapshot this agent's
    /// loop publishes, without queueing anything for the loop.
    pub fn status_reader(&self) -> status_snapshot::StatusReader {
        status_snapshot::StatusReader::new(
            self.status_tx.subscribe(),
            self.supervisor.grill().clone(),
        )
    }

    /// Every instance's status, read the way a status request reads it:
    /// published now, then completed with the runtime's evidence under the
    /// shared `STATUS_RUNTIME_READ_TIMEOUT`.
    #[cfg(test)]
    pub(super) async fn get_status(&self) -> Vec<InstanceStatus> {
        let snapshot = self.publish_status();
        status_snapshot::read_status(self.supervisor.grill(), &snapshot).await
    }
}

/// What a state report's runtime inventory read found.
enum ReportInventory {
    /// Every launch the runtime holds, by instance.
    Complete(std::collections::HashMap<crate::grill::InstanceId, crate::grill::RuntimeLaunch>),
    /// Two launches claim one instance: no execution can be trusted.
    Ambiguous,
    /// Not read in time, or the runtime can't enumerate its launches.
    Unread,
}
