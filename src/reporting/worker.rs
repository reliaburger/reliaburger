/// Worker-side report sender.
///
/// Runs on every node as a spawned task. Periodically collects state from
/// the local agent and sends a `StateReport` to the assigned council
/// member, and sends one sooner when the agent has news (#3374). The timer
/// is the safety net: it fires whatever happens to an early report.
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::config::node::ReportingTreeSection;
use crate::grill::state::ContainerState;
use crate::meat::NodeId;
use crate::mustard::membership::MembershipSnapshot;

use super::assignment::assign_parent;
use super::early::EarlyBudget;
use super::transport::ReportingTransport;
use super::types::{
    AppResourceUsage, CapacityRefusal, EgressAffectedWorkload, EgressEnforcementEvidence,
    EgressEnforcementStatus, JobReservations, NodeCapabilityReport, NodeReadinessReport,
    ReportHealthStatus, ReportingMessage, ResourceUsage, RolloutReport, RunningApp, StateReport,
};

/// Snapshot of a single workload instance, provided by the agent.
///
/// This is the data the agent extracts from `WorkloadSupervisor`
/// without exposing the full supervisor type. The worker maps this
/// to `RunningApp` for the StateReport.
#[derive(Debug, Clone)]
pub struct InstanceSnapshot {
    /// Original execution identity, when durable runtime evidence is available.
    pub execution: Option<crate::grill::RuntimeExecution>,
    /// App name.
    pub app_name: String,
    /// Namespace the app belongs to.
    pub namespace: String,
    /// Instance index (parsed from InstanceId, e.g. "web-0" -> 0).
    pub instance_id: u32,
    /// OCI image reference (or empty for process workloads).
    pub image: String,
    /// Allocated host port.
    pub port: Option<u16>,
    /// Current container state.
    pub container_state: ContainerState,
    /// Consecutive unhealthy probe count.
    pub consecutive_unhealthy: u32,
    /// When the instance was created (for uptime calculation).
    pub uptime: Duration,
    /// CPU requested by the instance's spec (millicores).
    pub cpu_request_millicores: u32,
    /// Memory requested by the instance's spec (MB).
    pub memory_request_mb: u32,
    /// GPUs requested by the instance's spec.
    pub gpu_request: u32,
    /// Live egress policy evidence for this instance.
    pub egress_enforcement: EgressEnforcementStatus,
}

/// Full snapshot of the agent's state for building a StateReport.
#[derive(Debug, Clone)]
pub struct AgentSnapshot {
    /// All running instances.
    pub instances: Vec<InstanceSnapshot>,
    /// Allocated ports across all instances.
    pub allocated_ports: Vec<u16>,
    /// Schedulable CPU capacity (system total minus reserved).
    pub capacity_cpu_millicores: u32,
    /// Schedulable memory capacity (system total minus reserved).
    pub capacity_memory_mb: u32,
    /// GPUs the node offers: detected cards, when GPUs are enabled.
    pub capacity_gpus: u32,
    /// Live capabilities used by the scheduler for placement.
    pub capabilities: crate::meat::cluster_state::NodeCapabilities,
    /// Critical long-lived-task evidence, absent on pre-M1 nodes.
    pub readiness: Option<crate::bun::readiness::NodeReadinessEvidence>,
    /// Whether a live egress enforcement incident is still active.
    pub egress_degraded: bool,
    /// Workloads fenced during the active incident.
    pub egress_affected_workloads: Vec<EgressAffectedWorkload>,
    /// Execution-budget capacity held by task attempts and reusable
    /// executors (app replicas excluded).
    pub job_reservations: JobReservations,
    /// Apps whose placement here failed for lack of capacity.
    pub capacity_refusals: Vec<CapacityRefusal>,
    /// The app versions the placement reconciler last finished deploying.
    pub rollouts: Vec<RolloutReport>,
}

/// How many stale windows (`stale_report_timeout_secs`) a busy agent loop
/// may go unanswered while the worker keeps re-sending the state the loop
/// last observed. Past this the worker stops reporting, so a wedged loop
/// still fences the node.
const BUSY_LOOP_STALE_WINDOWS: u32 = 4;

/// How long the worker waits for the agent loop to answer a snapshot request.
const SNAPSHOT_DEADLINE: Duration = Duration::from_secs(2);

/// How long a wake-up waits for more of the same before the worker reports,
/// so a burst of changes makes one report.
const COALESCE_WINDOW: Duration = Duration::from_millis(50);

/// How long the worker waits for `buildah --version` before reporting no
/// buildah.
const BUILDAH_PROBE_DEADLINE: Duration = Duration::from_secs(2);

/// Whether `program --version` succeeds within `deadline`.
///
/// `tokio::process` waits for the child without blocking a runtime thread,
/// and `kill_on_drop` kills a child that is still running when the timeout
/// drops the future, so a hanging buildah costs the deadline and leaves
/// nothing behind (#2459).
async fn probe_buildah(program: &Path, deadline: Duration) -> bool {
    let output = tokio::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(deadline, output).await {
        Ok(Ok(out)) => out.status.success(),
        Ok(Err(_)) => false,
        Err(_) => {
            crate::diag!(
                "report worker: {} --version timed out after {}s; reporting has_buildah = false",
                program.display(),
                deadline.as_secs_f32()
            );
            false
        }
    }
}

/// The last snapshot the agent loop answered, and when.
struct ObservedSnapshot {
    snapshot: AgentSnapshot,
    /// Monotonic, for ageing out a wedged loop.
    observed_at: tokio::time::Instant,
    /// Wall clock, carried as the report's timestamp when re-sent.
    observed_wall: SystemTime,
}

/// Request sent to the agent to collect a state snapshot.
///
/// The agent handles this in its event loop and responds with an
/// `AgentSnapshot` via the oneshot channel.
pub struct CollectSnapshotRequest {
    pub response: oneshot::Sender<AgentSnapshot>,
}

/// Periodically sends state reports to the assigned council member.
pub struct ReportWorker<T: ReportingTransport> {
    node_id: NodeId,
    transport: T,
    config: ReportingTreeSection,
    /// Address of the current parent council member.
    parent_address: Option<SocketAddr>,
    /// Channel to request state snapshots from the agent.
    snapshot_tx: mpsc::Sender<CollectSnapshotRequest>,
    /// Receives council membership updates as `(NodeId, SocketAddr)` pairs.
    council_rx: watch::Receiver<Vec<(NodeId, SocketAddr)>>,
    shutdown: CancellationToken,
    /// Whether `buildah` answers `--version`, probed once when the worker
    /// starts running and carried in every report (build routing, Phase 12
    /// F2).
    has_buildah: bool,
    /// The program the probe runs: `buildah`, found on `PATH`.
    buildah_program: PathBuf,
    /// How long the probe waits: [`BUILDAH_PROBE_DEADLINE`]. A test running
    /// a freshly written script gives it longer, since a busy Mac can take
    /// seconds to assess a new executable (#2955).
    buildah_probe_deadline: Duration,
    /// Live readiness evidence, read directly so a busy agent loop can't
    /// hold it back. `None` falls back to the snapshot's copy.
    readiness: Option<crate::bun::readiness::ReadinessTracker>,
    /// What the agent loop last reported, re-sent while the loop is busy.
    last_observed: Option<ObservedSnapshot>,
    /// Notified by the agent when it has news the leader acts on.
    wake: Arc<Notify>,
    /// Gossip's members, whose number sizes the early-report budget.
    /// `None` counts this node alone.
    members: Option<watch::Receiver<Vec<MembershipSnapshot>>>,
    /// How many early reports this node may send.
    early: EarlyBudget,
    /// Whether the last report got through. Until one has, and after one
    /// fails, only the timer sends.
    delivered: bool,
}

/// Why the worker sends a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// The timer fired, or the leader changed.
    Due,
    /// The agent had news.
    Early,
}

impl<T: ReportingTransport> ReportWorker<T> {
    /// Create a new report worker.
    pub fn new(
        node_id: NodeId,
        transport: T,
        config: ReportingTreeSection,
        snapshot_tx: mpsc::Sender<CollectSnapshotRequest>,
        council_rx: watch::Receiver<Vec<(NodeId, SocketAddr)>>,
        shutdown: CancellationToken,
    ) -> Self {
        // Compute initial parent from current council membership
        let parent_address = Self::compute_parent(&node_id, &council_rx.borrow());
        Self {
            node_id,
            transport,
            config,
            parent_address,
            snapshot_tx,
            council_rx,
            shutdown,
            has_buildah: false,
            buildah_program: PathBuf::from("buildah"),
            buildah_probe_deadline: BUILDAH_PROBE_DEADLINE,
            readiness: None,
            last_observed: None,
            wake: Arc::default(),
            members: None,
            early: EarlyBudget::default(),
            delivered: false,
        }
    }

    /// Report early when `wake` is notified, as often as a cluster of
    /// `members` can take.
    pub fn with_wake(
        mut self,
        wake: Arc<Notify>,
        members: watch::Receiver<Vec<MembershipSnapshot>>,
    ) -> Self {
        self.wake = wake;
        self.members = Some(members);
        self
    }

    /// Read readiness evidence straight from the node's tracker instead of
    /// only through the agent loop.
    pub fn with_readiness(mut self, readiness: crate::bun::readiness::ReadinessTracker) -> Self {
        self.readiness = Some(readiness);
        self
    }

    /// Run the worker event loop until shutdown.
    pub async fn run(&mut self) {
        // One probe as the worker starts; buildah appearing later needs an
        // agent restart, which is fine for a build host.
        self.has_buildah = probe_buildah(&self.buildah_program, self.buildah_probe_deadline).await;
        let interval_duration = Duration::from_secs(self.config.report_interval_secs);
        let mut interval = tokio::time::interval(interval_duration);
        // Skip the first tick (fires immediately)
        interval.tick().await;

        // Set to false when the leader-target watch closes. Polling a closed
        // watch resolves instantly with Err on every iteration — a hot spin
        // (CP10) — so the guard drops that select arm instead of the worker:
        // reporting must outlive the maintainer, degraded to the last known
        // target, and only the shutdown token ends this task.
        let mut watch_open = true;

        // When to send the early report a wake-up asked for. It's a hint on
        // top of the timer, which keeps its own cadence: whatever happens to
        // a wake-up, the next tick reports the same state (#3374).
        let mut early_at: Option<tokio::time::Instant> = None;
        // Its own handle, so the `select!` can wait on it while another arm
        // borrows the worker.
        let wake = Arc::clone(&self.wake);

        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                _ = interval.tick() => {
                    // Any report carries the news a wake-up announced.
                    early_at = None;
                    self.send_report_until_shutdown(Trigger::Due).await;
                }
                _ = wake.notified(), if early_at.is_none() => {
                    early_at = self.early_report_time();
                }
                _ = tokio::time::sleep_until(early_at.unwrap_or_else(tokio::time::Instant::now)),
                    if early_at.is_some() => {
                    early_at = None;
                    self.early.spend(
                        tokio::time::Instant::now(),
                        self.cluster_size(),
                        interval_duration,
                    );
                    self.send_report_until_shutdown(Trigger::Early).await;
                }
                result = self.council_rx.changed(), if watch_open => {
                    match result {
                        Ok(()) => {
                            // Re-point immediately on a leader change so a
                            // fresh leader's aggregator fills without waiting
                            // out the report interval.
                            if self.update_parent() {
                                early_at = None;
                                self.send_report_until_shutdown(Trigger::Due).await;
                            }
                        }
                        Err(_) => {
                            watch_open = false;
                            if !self.shutdown.is_cancelled() {
                                crate::diag!(
                                    "report worker: leader-target channel closed; \
                                     reporting to the last known target"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// When a report for a wake-up that came now may go, or `None` to leave
    /// it to the timer.
    ///
    /// The timer has it until a report gets through: the first one, and the
    /// next one after a failure. An early try during an outage would only
    /// lengthen the sender's reconnect backoff, and could have the tick's
    /// own attempt refused.
    fn early_report_time(&self) -> Option<tokio::time::Instant> {
        if !self.delivered {
            return None;
        }
        let now = tokio::time::Instant::now();
        let interval = Duration::from_secs(self.config.report_interval_secs);
        Some(
            self.early
                .earliest(now, self.cluster_size(), interval)
                .max(now + COALESCE_WINDOW),
        )
    }

    /// How many nodes gossip says the cluster has, this one included.
    fn cluster_size(&self) -> usize {
        self.members
            .as_ref()
            .map_or(1, |members| members.borrow().len())
    }

    /// Recompute the parent assignment from the current council membership.
    /// Returns `true` if the parent actually changed.
    fn update_parent(&mut self) -> bool {
        let council = self.council_rx.borrow().clone();
        let new_parent = Self::compute_parent(&self.node_id, &council);
        let changed = new_parent != self.parent_address;
        self.parent_address = new_parent;
        changed
    }

    /// Determine the parent address from a council membership list.
    fn compute_parent(node_id: &NodeId, council: &[(NodeId, SocketAddr)]) -> Option<SocketAddr> {
        let council_ids: Vec<NodeId> = council.iter().map(|(id, _)| id.clone()).collect();
        let parent_id = assign_parent(node_id, &council_ids)?;
        council
            .iter()
            .find(|(id, _)| *id == parent_id)
            .map(|(_, addr)| *addr)
    }

    async fn send_report_until_shutdown(&mut self, trigger: Trigger) {
        let shutdown = self.shutdown.clone();
        tokio::select! {
            _ = shutdown.cancelled() => {},
            _ = self.send_report(trigger) => {},
        }
    }

    /// Collect state and send a report to the parent.
    ///
    /// A report proves two things: the node is alive, and here is what it
    /// runs. Only the second needs the agent loop. When the loop is too busy
    /// to answer in time, the worker re-sends the state the loop last
    /// observed. The leader learns nothing new, but it doesn't mistake a
    /// busy node for a dead one and move its apps away. A loop that stays
    /// silent for `BUSY_LOOP_STALE_WINDOWS` stale windows is treated as
    /// wedged, and the worker stops reporting.
    ///
    /// That's for the timer. An early report the loop can't answer isn't
    /// sent: the old state is no news.
    async fn send_report(&mut self, trigger: Trigger) {
        let parent = match self.parent_address {
            Some(addr) => addr,
            None => return, // no council — nothing to report to
        };
        // What the agent announced up to here is in the state it's about to
        // be asked for, so that wake-up is spent. One that comes later stays.
        {
            let mut pending = std::pin::pin!(self.wake.notified());
            pending.as_mut().enable();
        }

        let (snapshot, observed_wall) = match self.collect_snapshot().await {
            Some(snapshot) => {
                let observed_wall = SystemTime::now();
                self.last_observed = Some(ObservedSnapshot {
                    snapshot: snapshot.clone(),
                    observed_at: tokio::time::Instant::now(),
                    observed_wall,
                });
                (snapshot, observed_wall)
            }
            None if trigger == Trigger::Early => return,
            None => match self.recent_observation() {
                Some(observed) => {
                    crate::diag!(
                        "report worker: agent loop did not answer within {}s; \
                         re-sending the state it observed {}s ago",
                        SNAPSHOT_DEADLINE.as_secs(),
                        observed.observed_at.elapsed().as_secs()
                    );
                    (observed.snapshot.clone(), observed.observed_wall)
                }
                None => {
                    crate::diag!(
                        "report worker: snapshot collection failed or timed out, \
                         and no recent observation to re-send"
                    );
                    return;
                }
            },
        };

        let capability_report = self.build_capability_report(&snapshot);
        let evidence = match &self.readiness {
            Some(tracker) => Some(tracker.snapshot().await),
            None => snapshot.readiness.clone(),
        };
        let readiness_report = evidence.map(|evidence| NodeReadinessReport {
            node_id: self.node_id.clone(),
            evidence,
        });
        let mut report = self.build_report(snapshot);
        report.timestamp = observed_wall;
        let mut messages = vec![
            ReportingMessage::Report(report),
            ReportingMessage::CapabilityReport(capability_report),
        ];
        if let Some(report) = readiness_report {
            messages.push(ReportingMessage::NodeReadinessReport(report));
        }
        self.delivered = true;
        for message in messages {
            if let Err(error) = self.transport.send(parent, &message).await {
                crate::diag!(
                    "report worker: admission at {parent} failed; next tick collects fresh state: {error}"
                );
                self.delivered = false;
            }
        }
    }

    /// The last loop-answered snapshot, if it is young enough to re-send.
    /// An agent loop that has exited is gone, not busy: nothing to re-send.
    fn recent_observation(&self) -> Option<&ObservedSnapshot> {
        if self.snapshot_tx.is_closed() {
            return None;
        }
        // Validation caps the timeout; saturating keeps an unvalidated config
        // from panicking the worker.
        let grace = Duration::from_secs(self.config.stale_report_timeout_secs)
            .saturating_mul(BUSY_LOOP_STALE_WINDOWS);
        self.last_observed
            .as_ref()
            .filter(|observed| observed.observed_at.elapsed() <= grace)
    }

    /// Request a snapshot from the agent via the command channel.
    async fn collect_snapshot(&self) -> Option<AgentSnapshot> {
        let (tx, rx) = oneshot::channel();
        let request = CollectSnapshotRequest { response: tx };

        // Queue admission and the response share one deadline.
        tokio::time::timeout(SNAPSHOT_DEADLINE, async {
            self.snapshot_tx.send(request).await.ok()?;
            rx.await.ok()
        })
        .await
        .ok()
        .flatten()
    }

    /// Build a StateReport from an agent snapshot.
    ///
    /// Terminal instances (stopped, failed, completed jobs) are excluded
    /// from `running_apps` and from the resource-usage sums: they hold no
    /// resources any more, and counting them made the leader see phantom
    /// capacity commitments (CP6).
    fn build_report(&self, snapshot: AgentSnapshot) -> StateReport {
        let active: Vec<&InstanceSnapshot> = snapshot
            .instances
            .iter()
            .filter(|inst| !is_terminal_state(inst.container_state))
            .collect();

        let running_apps = active
            .iter()
            .map(|inst| {
                let health_status = match inst.container_state {
                    ContainerState::Running => ReportHealthStatus::Healthy,
                    ContainerState::HealthWait | ContainerState::Starting => {
                        ReportHealthStatus::Starting
                    }
                    ContainerState::Unhealthy => ReportHealthStatus::Unhealthy {
                        consecutive_failures: inst.consecutive_unhealthy,
                    },
                    _ => ReportHealthStatus::Unknown,
                };

                RunningApp {
                    execution: inst.execution.clone(),
                    app_name: inst.app_name.clone(),
                    namespace: inst.namespace.clone(),
                    instance_id: inst.instance_id,
                    image: inst.image.clone(),
                    port: inst.port,
                    health_status,
                    uptime: inst.uptime,
                    resource_usage: AppResourceUsage {
                        cpu_millicores: inst.cpu_request_millicores,
                        memory_mb: inst.memory_request_mb,
                    },
                }
            })
            .collect();

        // "Used" is the sum of requests over ACTIVE instances — the
        // commitments the scheduler must respect, not measured load.
        let cpu_used: u32 = active.iter().map(|i| i.cpu_request_millicores).sum();
        let memory_used: u32 = active.iter().map(|i| i.memory_request_mb).sum();
        let gpu_used: u32 = active.iter().map(|i| i.gpu_request).sum();

        StateReport {
            node_id: self.node_id.clone(),
            timestamp: SystemTime::now(),
            running_apps,
            cached_specs: vec![],
            rollouts: snapshot.rollouts,
            resource_usage: ResourceUsage {
                cpu_used_millicores: cpu_used,
                memory_used_mb: memory_used,
                disk_used_mb: 0,
                gpu_used,
                gpu_total: snapshot.capacity_gpus,
                allocated_ports: snapshot.allocated_ports,
                cpu_total_millicores: snapshot.capacity_cpu_millicores,
                memory_total_mb: snapshot.capacity_memory_mb,
            },
            job_reservations: snapshot.job_reservations,
            capacity_refusals: snapshot.capacity_refusals,
            event_log: vec![],
            has_buildah: self.has_buildah,
        }
    }

    /// Build the capability message sent after each `StateReport`.
    fn build_capability_report(&self, snapshot: &AgentSnapshot) -> NodeCapabilityReport {
        NodeCapabilityReport {
            node_id: self.node_id.clone(),
            capabilities: snapshot.capabilities.clone(),
            egress_enforcement: snapshot
                .instances
                .iter()
                .filter(|instance| {
                    instance.egress_enforcement != EgressEnforcementStatus::NotRequested
                })
                .map(|instance| EgressEnforcementEvidence {
                    app_name: instance.app_name.clone(),
                    namespace: instance.namespace.clone(),
                    instance_id: instance.instance_id,
                    status: instance.egress_enforcement,
                })
                .collect(),
            egress_degraded: snapshot.egress_degraded,
            egress_affected_workloads: snapshot.egress_affected_workloads.clone(),
        }
    }
}

/// Whether an instance state is terminal — no process, no held resources.
///
/// `Stopping` is deliberately NOT terminal: a draining instance still
/// occupies its port and memory until it finishes.
fn is_terminal_state(state: ContainerState) -> bool {
    matches!(state, ContainerState::Stopped | ContainerState::Failed)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporting::transport::InMemoryReportingNetwork;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// An executable shell script in its own temporary directory.
    #[cfg(unix)]
    fn script(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buildah");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, path)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hanging_buildah_probe_does_not_block_the_worker() {
        // #2459: a buildah that hangs (a stuck storage lock, a dead NFS
        // mount on PATH) must cost the worker the probe's deadline, not a
        // runtime thread for as long as it hangs.
        let (_dir, hanging) = script("exec sleep 30");
        // Half the hang: a busy host gets room to spawn and kill the
        // script, and a probe that waited the hang out still fails (#2955).
        let started = std::time::Instant::now();
        let probed = tokio::time::timeout(
            Duration::from_secs(15),
            probe_buildah(&hanging, Duration::from_millis(200)),
        )
        .await;
        assert_eq!(probed, Ok(false));
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the probe held the thread for {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_first_report_carries_the_probed_buildah() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();
        let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
        spawn_fake_agent(snapshot_rx, shutdown.clone());
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            worker_transport,
            test_config(),
            snapshot_tx,
            council_rx,
            shutdown.clone(),
        );
        let (_dir, works) = script("exit 0");
        worker.buildah_program = works;
        worker.buildah_probe_deadline = Duration::from_secs(20);
        let handle = tokio::spawn(async move { worker.run().await });

        let (_, _, message) =
            tokio::time::timeout(Duration::from_secs(40), council_transport.recv())
                .await
                .expect("no report arrived")
                .unwrap();
        let ReportingMessage::Report(report) = message else {
            panic!("expected a report first")
        };
        assert!(report.has_buildah);
        shutdown.cancel();
        let _ = handle.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_buildah_reports_what_the_program_says() {
        let (_ok_dir, works) = script("exit 0");
        let (_fail_dir, fails) = script("exit 1");
        assert!(probe_buildah(&works, Duration::from_secs(5)).await);
        assert!(!probe_buildah(&fails, Duration::from_secs(5)).await);
        let missing = std::path::Path::new("/nonexistent/buildah");
        assert!(!probe_buildah(missing, Duration::from_secs(5)).await);
    }

    fn test_config() -> ReportingTreeSection {
        ReportingTreeSection {
            report_interval_secs: 1,
            max_events_per_report: 100,
            stale_report_timeout_secs: 30,
            stale_node_grace_secs: 300,
        }
    }

    /// The state a fake agent reports: one healthy `web` instance.
    fn fake_snapshot() -> AgentSnapshot {
        AgentSnapshot {
            capabilities: crate::meat::cluster_state::NodeCapabilities {
                dns: crate::onion::dns::DnsCapability {
                    enabled: true,
                    ready: true,
                    ipv4: true,
                    ipv6: false,
                    workload_reachable: true,
                },
                ..Default::default()
            },
            readiness: Some(crate::bun::readiness::NodeReadinessEvidence {
                ready: true,
                observed_at_unix_ms: 1,
                subsystems: Vec::new(),
            }),
            egress_degraded: true,
            egress_affected_workloads: vec![EgressAffectedWorkload {
                app_name: "web".to_string(),
                namespace: "default".to_string(),
            }],
            instances: vec![InstanceSnapshot {
                execution: None,
                app_name: "web".to_string(),
                namespace: "default".to_string(),
                instance_id: 0,
                image: "nginx:latest".to_string(),
                port: Some(8080),
                container_state: ContainerState::Running,
                consecutive_unhealthy: 0,
                uptime: Duration::from_secs(120),
                cpu_request_millicores: 250,
                memory_request_mb: 128,
                gpu_request: 0,
                egress_enforcement: Default::default(),
            }],
            allocated_ports: vec![8080],
            capacity_cpu_millicores: 7500,
            capacity_memory_mb: 15_872,
            capacity_gpus: 0,
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
            rollouts: Vec::new(),
        }
    }

    /// Helper: spawn a fake agent that responds to snapshot requests.
    fn spawn_fake_agent(
        mut rx: mpsc::Receiver<CollectSnapshotRequest>,
        shutdown: CancellationToken,
    ) {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    req = rx.recv() => {
                        if let Some(req) = req {
                            let _ = req.response.send(fake_snapshot());
                        } else {
                            break;
                        }
                    }
                }
            }
        });
    }

    #[tokio::test(start_paused = true)]
    async fn full_snapshot_queue_does_not_prevent_worker_shutdown() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let (snapshot_tx, _snapshot_rx) = mpsc::channel(1);
        let (response, _rx) = oneshot::channel();
        snapshot_tx
            .send(CollectSnapshotRequest { response })
            .await
            .unwrap();
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let shutdown = CancellationToken::new();
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            test_config(),
            snapshot_tx,
            council_rx,
            shutdown.clone(),
        );
        let task = tokio::spawn(async move { worker.run().await });
        tokio::time::sleep(Duration::from_secs(2)).await;
        shutdown.cancel();
        tokio::time::timeout(Duration::from_millis(100), task)
            .await
            .expect("worker remained stuck admitting a snapshot request")
            .unwrap();
    }

    /// Answer the next snapshot request, as a free agent loop would.
    async fn answer_one(rx: &mut mpsc::Receiver<CollectSnapshotRequest>) {
        let request = rx.recv().await.unwrap();
        let _ = request.response.send(fake_snapshot());
    }

    fn stall_config() -> ReportingTreeSection {
        ReportingTreeSection {
            report_interval_secs: 5,
            max_events_per_report: 100,
            stale_report_timeout_secs: 30,
            stale_node_grace_secs: 300,
        }
    }

    async fn received_reports(
        transport: &crate::reporting::transport::InMemoryReportingTransport,
    ) -> Vec<ReportingMessage> {
        let mut messages = Vec::new();
        while let Ok(Some((_, _, message))) =
            tokio::time::timeout(Duration::from_millis(10), transport.recv()).await
        {
            messages.push(message);
        }
        messages
    }

    /// V02 final tier: the agent loop was busy for over a minute during the
    /// `relish test` pulse, every snapshot request missed its deadline, and
    /// the leader marked a healthy node stale and moved its apps away. A
    /// busy loop must not silence the node: the worker re-sends what the
    /// loop last observed, and fresh readiness from the tracker.
    #[tokio::test(start_paused = true)]
    async fn busy_agent_loop_still_sends_the_last_observed_state() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let council = net.register(addr(2)).await;
        let (snapshot_tx, mut snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let readiness = crate::bun::readiness::ReadinessTracker::new();
        readiness.register("agent", true).await;
        readiness.ready("agent").await;
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            stall_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        )
        .with_readiness(readiness);

        tokio::join!(
            worker.send_report(Trigger::Due),
            answer_one(&mut snapshot_rx)
        );
        assert_eq!(received_reports(&council).await.len(), 3);

        // The loop is now stuck: requests queue up and nobody answers.
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            worker.send_report(Trigger::Due).await;
            let messages = received_reports(&council).await;
            let Some(ReportingMessage::Report(report)) = messages.first() else {
                panic!("a busy agent loop silenced the node: {messages:?}");
            };
            assert_eq!(report.running_apps.len(), 1);
            assert_eq!(report.running_apps[0].app_name, "web");
            let readiness = messages
                .iter()
                .find_map(|message| match message {
                    ReportingMessage::NodeReadinessReport(report) => Some(report),
                    _ => None,
                })
                .expect("readiness must keep flowing");
            assert!(readiness.evidence.ready);
            // Fresh from the tracker, not the snapshot's copy (stamped 1).
            assert!(readiness.evidence.observed_at_unix_ms > 1);
        }
    }

    /// A loop that never answers again is wedged, not busy. After the grace
    /// the worker stops reporting, so the leader still fences the node.
    #[tokio::test(start_paused = true)]
    async fn wedged_agent_loop_stops_reports_after_the_grace() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let council = net.register(addr(2)).await;
        let (snapshot_tx, mut snapshot_rx) = mpsc::channel(64);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            stall_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        );
        tokio::join!(
            worker.send_report(Trigger::Due),
            answer_one(&mut snapshot_rx)
        );
        assert_eq!(received_reports(&council).await.len(), 3);

        // Four stale windows of 30 s: 120 s of grace.
        tokio::time::sleep(Duration::from_secs(121)).await;
        worker.send_report(Trigger::Due).await;
        assert!(
            received_reports(&council).await.is_empty(),
            "a wedged loop kept the node looking alive"
        );
    }

    /// An agent loop that has exited isn't busy. Its last state must not
    /// keep the node looking alive.
    #[tokio::test(start_paused = true)]
    async fn exited_agent_loop_is_not_covered_for() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let council = net.register(addr(2)).await;
        let (snapshot_tx, mut snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            stall_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        );
        tokio::join!(
            worker.send_report(Trigger::Due),
            answer_one(&mut snapshot_rx)
        );
        assert_eq!(received_reports(&council).await.len(), 3);
        drop(snapshot_rx);
        tokio::time::sleep(Duration::from_secs(5)).await;
        worker.send_report(Trigger::Due).await;
        assert!(received_reports(&council).await.is_empty());
    }

    /// With no observation at all there is nothing honest to send.
    #[tokio::test(start_paused = true)]
    async fn silent_agent_loop_sends_nothing_before_its_first_answer() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let council = net.register(addr(2)).await;
        let (snapshot_tx, _snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            stall_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        );
        worker.send_report(Trigger::Due).await;
        assert!(received_reports(&council).await.is_empty());
    }

    /// The agent's side of an early-report test: a loop that answers every
    /// snapshot request with the state as it is now, and the wake-up the
    /// agent sends when it has news.
    #[derive(Clone)]
    struct TestAgent {
        state: Arc<std::sync::Mutex<ContainerState>>,
        wake: Arc<Notify>,
    }

    impl TestAgent {
        fn new(state: ContainerState) -> Self {
            Self {
                state: Arc::new(std::sync::Mutex::new(state)),
                wake: Arc::default(),
            }
        }

        fn becomes(&self, state: ContainerState) {
            *self.state.lock().unwrap() = state;
            self.wake.notify_one();
        }

        async fn serve(self, mut requests: mpsc::Receiver<CollectSnapshotRequest>) {
            while let Some(request) = requests.recv().await {
                let mut snapshot = fake_snapshot();
                snapshot.instances[0].container_state = *self.state.lock().unwrap();
                let _ = request.response.send(snapshot);
            }
        }
    }

    /// Run a worker that reports every 5 s to the council member at
    /// `addr(2)`, with `agent` answering it in a cluster of `nodes`, while
    /// `script` plays. Everything runs in this one task, so the paused
    /// clock moves only when they all wait.
    async fn while_reporting<F: std::future::Future<Output = ()>>(
        net: &InMemoryReportingNetwork,
        agent: &TestAgent,
        nodes: usize,
        script: F,
    ) {
        let transport = net.register(addr(1)).await;
        let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let members = (0..nodes)
            .map(|i| MembershipSnapshot {
                node_id: NodeId::new(format!("n{i}")),
                address: addr(9000),
                state: crate::mustard::state::NodeState::Alive,
                incarnation: 1,
                is_council: false,
                is_leader: false,
                labels: std::collections::BTreeMap::new().into(),
                first_seen: std::time::Instant::now(),
                resources: None,
            })
            .collect();
        let (_members_tx, members_rx) = watch::channel(members);
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            stall_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        )
        .with_wake(Arc::clone(&agent.wake), members_rx);
        worker.buildah_program = PathBuf::from("/nonexistent/buildah");
        tokio::select! {
            _ = worker.run() => panic!("the worker stopped"),
            _ = agent.clone().serve(snapshot_rx) => panic!("the agent stopped"),
            _ = script => {}
        }
    }

    /// The next state report the council member hears, and when.
    async fn next_report(
        council: &crate::reporting::transport::InMemoryReportingTransport,
    ) -> (StateReport, tokio::time::Instant) {
        loop {
            let (_, _, message) = tokio::time::timeout(INTERVAL * 4, council.recv())
                .await
                .expect("the node went silent")
                .unwrap();
            if let ReportingMessage::Report(report) = message {
                return (report, tokio::time::Instant::now());
            }
        }
    }

    /// The state reports the council member hears in the next `time`.
    async fn reports_in(
        council: &crate::reporting::transport::InMemoryReportingTransport,
        time: Duration,
    ) -> usize {
        let until = tokio::time::Instant::now() + time;
        let mut heard = 0;
        while tokio::time::timeout_at(until, next_report(council))
            .await
            .is_ok()
        {
            heard += 1;
        }
        heard
    }

    const INTERVAL: Duration = Duration::from_secs(5);

    /// #3374: the leader hears that a replacement is healthy when it turns
    /// healthy, not up to five seconds later.
    #[tokio::test(start_paused = true)]
    async fn a_healthy_replacement_reaches_the_leader_without_waiting_for_a_tick() {
        let net = InMemoryReportingNetwork::new();
        let council = net.register(addr(2)).await;
        let agent = TestAgent::new(ContainerState::Starting);
        while_reporting(&net, &agent, 3, async {
            let (first, tick) = next_report(&council).await;
            assert_eq!(
                first.running_apps[0].health_status,
                ReportHealthStatus::Starting
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
            agent.becomes(ContainerState::Running);
            let (report, at) = next_report(&council).await;
            assert_eq!(
                report.running_apps[0].health_status,
                ReportHealthStatus::Healthy
            );
            let waited = at - tick - Duration::from_secs(1);
            assert!(
                waited < Duration::from_millis(200),
                "the news waited {waited:?}"
            );
            // The timer keeps its own cadence.
            let (_, next) = next_report(&council).await;
            assert_eq!((next - tick).as_secs(), 5);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_makes_one_report() {
        let net = InMemoryReportingNetwork::new();
        let council = net.register(addr(2)).await;
        let agent = TestAgent::new(ContainerState::Starting);
        while_reporting(&net, &agent, 3, async {
            next_report(&council).await;
            for _ in 0..20 {
                agent.becomes(ContainerState::Unhealthy);
                tokio::time::sleep(Duration::from_millis(1)).await;
                agent.becomes(ContainerState::Running);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(
                reports_in(&council, Duration::from_secs(4)).await,
                1,
                "forty changes in 40 ms make one early report"
            );
            // The timer's, with how it ended.
            let (report, _) = next_report(&council).await;
            assert_eq!(
                report.running_apps[0].health_status,
                ReportHealthStatus::Healthy
            );
        })
        .await;
    }

    /// An app that flaps for a minute costs the leader what the budget
    /// allows and no more, and the timer's reports still arrive.
    #[tokio::test(start_paused = true)]
    async fn a_flapping_app_reports_no_faster_than_the_budget() {
        for (nodes, least, most) in [(3, 100, 4 + 120), (1_000, 5, 1 + 12)] {
            let net = InMemoryReportingNetwork::new();
            let council = net.register(addr(2)).await;
            let agent = TestAgent::new(ContainerState::Running);
            while_reporting(&net, &agent, nodes, async {
                next_report(&council).await;
                let flapping = async {
                    loop {
                        agent.becomes(ContainerState::Unhealthy);
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        agent.becomes(ContainerState::Running);
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                };
                let heard = tokio::select! {
                    _ = flapping => unreachable!(),
                    heard = reports_in(&council, Duration::from_secs(60)) => heard,
                };
                // The timer's own, give or take the one on the boundary.
                let timed = 12;
                assert!(
                    (least + timed..=most + timed + 1).contains(&heard),
                    "{nodes} nodes: {heard} reports in a minute"
                );
            })
            .await;
        }
    }

    /// The wake-up is a hint. News whose wake-up never came goes with the
    /// next tick.
    #[tokio::test(start_paused = true)]
    async fn a_lost_wake_up_still_converges_on_the_timer() {
        let net = InMemoryReportingNetwork::new();
        let council = net.register(addr(2)).await;
        let agent = TestAgent::new(ContainerState::Starting);
        while_reporting(&net, &agent, 3, async {
            let (_, tick) = next_report(&council).await;
            *agent.state.lock().unwrap() = ContainerState::Running;
            let (report, at) = next_report(&council).await;
            assert_eq!(
                report.running_apps[0].health_status,
                ReportHealthStatus::Healthy
            );
            assert!(at - tick <= INTERVAL + Duration::from_millis(50));
        })
        .await;
    }

    /// An early report that can't be delivered isn't retried early. The
    /// timer's next report carries the news, and until one gets through,
    /// wake-ups send nothing that could hold the timer's own attempt up.
    #[tokio::test(start_paused = true)]
    async fn a_failed_early_report_goes_with_the_next_tick() {
        let net = InMemoryReportingNetwork::new();
        let council = net.register(addr(2)).await;
        let agent = TestAgent::new(ContainerState::Starting);
        while_reporting(&net, &agent, 3, async {
            let (_, tick) = next_report(&council).await;
            net.partition(addr(1), addr(2)).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            agent.becomes(ContainerState::Running);
            tokio::time::sleep(Duration::from_secs(1)).await;
            net.heal().await;
            agent.wake.notify_one();
            let (report, at) = next_report(&council).await;
            assert_eq!(
                report.running_apps[0].health_status,
                ReportHealthStatus::Healthy
            );
            assert_eq!((at - tick).as_secs(), 5);
            // Reports get through again, so news goes early again.
            agent.becomes(ContainerState::Unhealthy);
            let (_, early) = next_report(&council).await;
            assert!(early - at < Duration::from_millis(200));
        })
        .await;
    }

    /// #3436: a cut connection that heals under the same leader. Nothing
    /// tells the worker it healed, so only its own timer brings the node
    /// back, within one interval.
    #[tokio::test(start_paused = true)]
    async fn reports_resume_within_an_interval_after_a_cut_heals() {
        let net = InMemoryReportingNetwork::new();
        let council = net.register(addr(2)).await;
        let agent = TestAgent::new(ContainerState::Running);
        while_reporting(&net, &agent, 3, async {
            next_report(&council).await;
            net.partition(addr(1), addr(2)).await;
            assert_eq!(reports_in(&council, INTERVAL * 3).await, 0);
            net.heal().await;
            let healed = tokio::time::Instant::now();
            let (_, at) = tokio::time::timeout(INTERVAL * 4, next_report(&council))
                .await
                .expect("the node never reported again after the cut healed");
            assert!(
                at - healed <= INTERVAL + Duration::from_millis(50),
                "the node stayed silent for {:?} after the heal",
                at - healed
            );
        })
        .await;
    }

    /// A busy agent loop is covered for on the timer only: re-sending its
    /// last state is no news, so a wake-up it can't answer sends nothing.
    #[tokio::test(start_paused = true)]
    async fn a_wake_up_the_agent_cannot_answer_re_sends_nothing() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let council = net.register(addr(2)).await;
        let (snapshot_tx, mut snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            stall_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        );
        tokio::join!(
            worker.send_report(Trigger::Due),
            answer_one(&mut snapshot_rx)
        );
        assert_eq!(received_reports(&council).await.len(), 3);
        worker.send_report(Trigger::Early).await;
        assert!(received_reports(&council).await.is_empty());
        worker.send_report(Trigger::Due).await;
        assert_eq!(received_reports(&council).await.len(), 3);
    }

    #[tokio::test]
    async fn sends_report_at_interval() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();

        let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
        spawn_fake_agent(snapshot_rx, shutdown.clone());

        let council = vec![(NodeId::new("c1"), addr(2))];
        let (_council_tx, council_rx) = watch::channel(council);

        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            worker_transport,
            test_config(),
            snapshot_tx,
            council_rx,
            shutdown.clone(),
        );

        let handle = tokio::spawn(async move { worker.run().await });

        // A report arrives after one interval (1 s); the bound is a hang
        // guard, as 2 s failed on a busy host (#2955).
        let result = tokio::time::timeout(Duration::from_secs(15), council_transport.recv()).await;
        assert!(result.is_ok(), "should receive a report");

        let (from, _, msg) = result.unwrap().unwrap();
        assert_eq!(from, addr(1));
        match msg {
            ReportingMessage::Report(r) => {
                assert_eq!(r.node_id, NodeId::new("w1"));
                assert_eq!(r.running_apps.len(), 1);
                assert_eq!(r.running_apps[0].app_name, "web");
                assert_eq!(r.running_apps[0].health_status, ReportHealthStatus::Healthy);
                // L6: reports must carry real capacity and commitments,
                // not the zeroed placeholders they used to.
                assert_eq!(r.resource_usage.cpu_used_millicores, 250);
                assert_eq!(r.resource_usage.memory_used_mb, 128);
                assert_eq!(r.resource_usage.cpu_total_millicores, 7500);
                assert_eq!(r.resource_usage.memory_total_mb, 15_872);
                assert_eq!(r.running_apps[0].resource_usage.cpu_millicores, 250);
            }
            _ => panic!("expected Report"),
        }

        let (_, _, msg) = tokio::time::timeout(Duration::from_secs(1), council_transport.recv())
            .await
            .expect("should receive capability evidence after the state report")
            .unwrap();
        let ReportingMessage::CapabilityReport(capability) = msg else {
            panic!("expected CapabilityReport");
        };
        assert_eq!(capability.node_id, NodeId::new("w1"));
        assert!(capability.egress_degraded);
        assert_eq!(
            capability.egress_affected_workloads,
            vec![EgressAffectedWorkload {
                app_name: "web".to_string(),
                namespace: "default".to_string(),
            }]
        );
        assert!(capability.capabilities.dns.can_resolve_internal());

        let (_, _, msg) = tokio::time::timeout(Duration::from_secs(1), council_transport.recv())
            .await
            .expect("should receive readiness after capability evidence")
            .unwrap();
        let ReportingMessage::NodeReadinessReport(readiness) = msg else {
            panic!("expected NodeReadinessReport");
        };
        assert!(readiness.evidence.ready);

        shutdown.cancel();
        let _ = handle.await;
    }

    fn instance(name: &str, state: ContainerState, cpu: u32, memory: u32) -> InstanceSnapshot {
        InstanceSnapshot {
            execution: None,
            app_name: name.to_string(),
            namespace: "default".to_string(),
            instance_id: 0,
            image: "app:v1".to_string(),
            port: None,
            container_state: state,
            consecutive_unhealthy: 0,
            uptime: Duration::from_secs(10),
            cpu_request_millicores: cpu,
            memory_request_mb: memory,
            gpu_request: 0,
            egress_enforcement: Default::default(),
        }
    }

    #[tokio::test]
    async fn reporting_preserves_the_original_execution_identity() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let (snapshot_tx, _) = mpsc::channel(1);
        let (_, council_rx) = watch::channel(Vec::new());
        let worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            test_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        );
        let mut instance = instance("web", ContainerState::Running, 250, 128);
        let execution = crate::grill::RuntimeExecution {
            instance_id: crate::grill::InstanceId("default__web-g7-0".into()),
            generation: crate::grill::RuntimeGeneration::process("private-generation"),
        };
        instance.execution = Some(execution.clone());
        let report = worker.build_report(AgentSnapshot {
            instances: vec![instance],
            capabilities: Default::default(),
            readiness: None,
            egress_degraded: false,
            egress_affected_workloads: vec![],
            allocated_ports: vec![],
            capacity_cpu_millicores: 8000,
            capacity_memory_mb: 16384,
            capacity_gpus: 0,
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
            rollouts: Vec::new(),
        });
        assert_eq!(report.running_apps[0].execution, Some(execution));
    }

    #[tokio::test]
    async fn state_report_counts_the_gpus_running_instances_request() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let (snapshot_tx, _) = mpsc::channel(1);
        let (_, council_rx) = watch::channel(Vec::new());
        let worker = ReportWorker::new(
            NodeId::new("w1"),
            transport,
            test_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        );
        let mut training = instance("train", ContainerState::Running, 250, 128);
        training.gpu_request = 2;
        let mut finished = instance("old", ContainerState::Stopped, 250, 128);
        finished.gpu_request = 4;
        let report = worker.build_report(AgentSnapshot {
            instances: vec![training, finished],
            capabilities: Default::default(),
            readiness: None,
            egress_degraded: false,
            egress_affected_workloads: vec![],
            allocated_ports: vec![],
            capacity_cpu_millicores: 8000,
            capacity_memory_mb: 16384,
            capacity_gpus: 8,
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
            rollouts: Vec::new(),
        });
        // A stopped instance holds no card.
        assert_eq!(report.resource_usage.gpu_used, 2);
        assert_eq!(report.resource_usage.gpu_total, 8);
    }

    #[tokio::test]
    async fn state_report_carries_task_and_executor_reservations() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let (snapshot_tx, _snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);
        let worker = ReportWorker::new(
            NodeId::new("w1"),
            worker_transport,
            test_config(),
            snapshot_tx,
            council_rx,
            CancellationToken::new(),
        );
        let jobs = JobReservations {
            cpu_millicores: 3000,
            memory_bytes: 6 << 30,
        };
        let refusal = CapacityRefusal {
            app_name: "api".to_string(),
            namespace: "default".to_string(),
            ordinals: vec![0, 2],
        };

        let report = worker.build_report(AgentSnapshot {
            instances: vec![instance("web", ContainerState::Running, 250, 128)],
            capabilities: Default::default(),
            readiness: None,
            egress_degraded: false,
            egress_affected_workloads: vec![],
            allocated_ports: vec![],
            capacity_cpu_millicores: 8000,
            capacity_memory_mb: 16384,
            capacity_gpus: 0,
            job_reservations: jobs,
            capacity_refusals: vec![refusal.clone()],
            rollouts: Vec::new(),
        });

        assert_eq!(report.job_reservations, jobs);
        assert_eq!(report.capacity_refusals, vec![refusal]);
        // App requests stay separate: admission reconciles those per instance.
        assert_eq!(report.resource_usage.cpu_used_millicores, 250);
        assert_eq!(report.resource_usage.memory_used_mb, 128);
    }

    #[tokio::test]
    async fn terminal_instances_are_excluded_from_running_and_capacity() {
        // CP6: 2 running + 3 terminal (stopped/failed/completed job) must
        // report 2 running apps and only THEIR resource commitments.
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();
        let (snapshot_tx, _snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);

        let worker = ReportWorker::new(
            NodeId::new("w1"),
            worker_transport,
            test_config(),
            snapshot_tx,
            council_rx,
            shutdown,
        );

        let snapshot = AgentSnapshot {
            capabilities: Default::default(),
            readiness: None,
            egress_degraded: false,
            egress_affected_workloads: Vec::new(),
            instances: vec![
                instance("web", ContainerState::Running, 250, 128),
                instance("api", ContainerState::Running, 300, 256),
                instance("done-job-1", ContainerState::Stopped, 500, 512),
                instance("done-job-2", ContainerState::Stopped, 500, 512),
                instance("crashed", ContainerState::Failed, 500, 512),
            ],
            allocated_ports: vec![],
            capacity_cpu_millicores: 8000,
            capacity_memory_mb: 16384,
            capacity_gpus: 0,
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
            rollouts: Vec::new(),
        };
        let report = worker.build_report(snapshot);

        assert_eq!(report.running_apps.len(), 2);
        let names: Vec<&str> = report
            .running_apps
            .iter()
            .map(|a| a.app_name.as_str())
            .collect();
        assert!(names.contains(&"web") && names.contains(&"api"));
        assert_eq!(report.resource_usage.cpu_used_millicores, 550);
        assert_eq!(report.resource_usage.memory_used_mb, 384);
    }

    #[tokio::test]
    async fn draining_instances_still_count_as_running() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();
        let (snapshot_tx, _snapshot_rx) = mpsc::channel(16);
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);

        let worker = ReportWorker::new(
            NodeId::new("w1"),
            worker_transport,
            test_config(),
            snapshot_tx,
            council_rx,
            shutdown,
        );

        let snapshot = AgentSnapshot {
            capabilities: Default::default(),
            readiness: None,
            egress_degraded: false,
            egress_affected_workloads: Vec::new(),
            instances: vec![instance("web", ContainerState::Stopping, 250, 128)],
            allocated_ports: vec![],
            capacity_cpu_millicores: 8000,
            capacity_memory_mb: 16384,
            capacity_gpus: 0,
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
            rollouts: Vec::new(),
        };
        let report = worker.build_report(snapshot);
        // A draining instance still holds its resources.
        assert_eq!(report.running_apps.len(), 1);
        assert_eq!(report.resource_usage.cpu_used_millicores, 250);
    }

    #[tokio::test]
    async fn worker_reports_to_last_known_target_after_the_watch_closes() {
        // CP10: a dropped leader-target sender used to make `changed()`
        // resolve instantly with Err on every iteration — a hot spin. The
        // worker must keep reporting to the last known target without
        // spinning; only the shutdown token ends it.
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let c1_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();
        let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
        spawn_fake_agent(snapshot_rx, shutdown.clone());
        let (council_tx, council_rx) = watch::channel(vec![(NodeId::new("c1"), addr(2))]);

        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            worker_transport,
            test_config(),
            snapshot_tx,
            council_rx,
            shutdown.clone(),
        );
        let handle = tokio::spawn(async move { worker.run().await });

        // Close the watch before the first report interval elapses.
        drop(council_tx);

        // The worker must still deliver a report to the last known target.
        let result = tokio::time::timeout(Duration::from_secs(5), c1_transport.recv()).await;
        assert!(
            result.is_ok(),
            "worker must keep reporting after the council watch closes"
        );

        // And it must still exit on shutdown (not spin, not hang).
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("worker must exit on shutdown")
            .unwrap();
    }

    #[tokio::test]
    async fn updates_parent_on_council_change() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let _c1_transport = net.register(addr(2)).await;
        let c2_transport = net.register(addr(3)).await;
        let shutdown = CancellationToken::new();

        let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
        spawn_fake_agent(snapshot_rx, shutdown.clone());

        // Start with council member c1 only
        let initial_council = vec![(NodeId::new("c1"), addr(2))];
        let (council_tx, council_rx) = watch::channel(initial_council);

        let mut worker = ReportWorker::new(
            NodeId::new("w1"),
            worker_transport,
            test_config(),
            snapshot_tx,
            council_rx,
            shutdown.clone(),
        );

        let handle = tokio::spawn(async move { worker.run().await });

        // Change council to c2 only
        council_tx.send(vec![(NodeId::new("c2"), addr(3))]).unwrap();

        // c2 should receive a report
        let result = tokio::time::timeout(Duration::from_secs(3), c2_transport.recv()).await;
        assert!(
            result.is_ok(),
            "c2 should receive a report after council change"
        );

        let (_, _, msg) = result.unwrap().unwrap();
        match msg {
            ReportingMessage::Report(r) => assert_eq!(r.node_id, NodeId::new("w1")),
            _ => panic!("expected Report"),
        }

        shutdown.cancel();
        let _ = handle.await;
    }

    /// #3374: a node that keeps reporting early keeps nothing else alive.
    /// Its writer lease runs out when it would have, the leader counts it
    /// as silent, and a failover waits its whole time for gossip's word.
    #[tokio::test(start_paused = true)]
    async fn an_early_report_renews_no_writer_lease_and_shortens_no_failover() {
        use crate::bun::failover::HomeWatch;
        use crate::meat::AppId;
        use crate::moves::types::Replica;
        use crate::moves::writer_lease::{
            FailoverTimings, FailoverView, LEASE, WriterContacts, book, should_fail_over,
        };
        use std::collections::{BTreeMap, BTreeSet};

        let replica = Replica {
            app: AppId::new("early-report-lease", "default"),
            ordinal: 0,
        };
        // The home's side: granted once, and never renewed.
        book().place(&BTreeMap::from([(replica.clone(), 1)]), 0);
        let lease = book().grant(&replica, 1, 0).expect("a lease");
        // The leader's side: that one grant, and a home gossip calls dead.
        let granted = std::time::Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, granted);
        assert!(contacts.record(&replica, granted));
        let home = NodeId::new("w1");
        let homes = BTreeSet::from([home.clone()]);
        let mut watch = HomeWatch::default();
        watch.dead_for(&homes, &BTreeSet::new(), granted);

        let net = InMemoryReportingNetwork::new();
        let council = net.register(addr(2)).await;
        let agent = TestAgent::new(ContainerState::Starting);
        while_reporting(&net, &agent, 3, async {
            next_report(&council).await;
            for state in [ContainerState::Running, ContainerState::Unhealthy] {
                agent.becomes(state);
                let (_, at) = next_report(&council).await;
                assert!(at.elapsed() < Duration::from_millis(1));
            }
        })
        .await;

        let now = u64::try_from(LEASE.as_nanos()).unwrap();
        let held = book().start_lease(&replica, 0).expect("still the lease");
        assert_eq!(held.expires_ns, lease.expires_ns);
        assert!(!book().all_leased(now));

        let timings = FailoverTimings::default();
        let mut may_fail_over = |after: Duration| {
            let now = granted + after;
            let view = FailoverView {
                home_dead_for: watch.dead_for(&homes, &BTreeSet::new(), now).remove(&home),
                home_silence: contacts.silence(&replica, now),
                quorum: true,
                standby_ready: true,
            };
            should_fail_over(&view, &timings)
        };
        assert!(!may_fail_over(
            timings.failover_after - Duration::from_secs(1)
        ));
        assert!(may_fail_over(timings.failover_after));
    }
}
