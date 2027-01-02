//! Bun agent event loop.
//!
//! Ties the supervisor, health checker, and container runtime together
//! into a single async event loop. Commands arrive over an `mpsc` channel;
//! health checks fire on a timer; shutdown is coordinated via a
//! `CancellationToken`.
//!
//! # The loop rule
//!
//! `run_loop` is the only owner of a node's state, so it runs one turn at a
//! time, and every caller waits for the turn in progress. A turn must be
//! short: the turn budget is 1 s ([`super::loop_meter::TURN_BUDGET`]), and
//! the V02 soak fails a tier on any turn over it. So:
//!
//! 1. An `await` that a turn reaches must not wait on anything slow: a
//!    runtime call, a council write, a subprocess, the network, a peer, the
//!    disk beyond one persist, or a client draining a channel. Move the work
//!    off the loop in one of the ways the agent already does:
//!    - **Answer from a task** when nothing on the loop needs the result
//!      (`logs`, `council_requests`, a node-kill's container kills).
//!    - **Let the task report back** through a `select!` branch when the
//!      loop has to finish the job: stop waits, identity signings, restart
//!      steps, state sweeps, and the [`follow_ups`] enum (upgrades, `nft`,
//!      egress DNS, node pressure).
//!    - **Have whoever drove the runtime read it**: a deploy worker or a
//!      restart step hands over the network reference it retained, the
//!      egress allowlist it resolved, and the [`launch_evidence`] of what it
//!      started (its execution included, for the discovery journal), with
//!      the step that records it.
//!    - **Start it, and collect it on a later turn** ([`off_loop_work`]):
//!      a step whose disk or runtime work isn't done within the turn fails
//!      with [`BunError::StillRunning`], and its caller asks again.
//!    - **Bound it by the turn's runtime budget**: reads a later turn can
//!      retry wait at most until [`BunAgent::turn_deadline`], which every
//!      such await in a turn shares (`tokio::time::timeout_at`). A fixed
//!      `tokio::time::timeout` is not this: a 1 s one is the whole turn
//!      budget, and the 0.1.3 final tier failed on one (#418).
//! 2. An await that stays inline without the turn's deadline carries a
//!    `// LOOP-INLINE: <why>` comment on its statement: an in-memory lock,
//!    an fsync'd persist (allowed, and bounded by the harness's slow-disk
//!    scenario), or the short sleep before an upgrade's exec. A consumer
//!    step's discovery-journal write is the exception: it waits only until
//!    the turn's deadline, then lands off the loop (#890).
//! 3. `loop_rule::every_inline_await_on_the_agent_loop_has_a_deadline_or_a_reason`
//!    walks every method a turn can reach and fails on an await with
//!    neither. Reviewers read the tags, not the whole call graph.
//! 4. The starvation harness (`tests::loop_harness`) proves it: each
//!    scenario makes one await slow and checks that a queued status is
//!    answered, and the worst turn ends, within the budget.
//!
//! Every turn is timed by branch ([`super::loop_meter`]) and exported as
//! `bun_agent_loop_turn_seconds`; any turn over 250 ms is logged with the
//! command, deploy op or consumer-sync step it ran, and with what its timed
//! slow awaits took ([`super::loop_meter::TurnPart`], #890).
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::config::app::AppSpec;
use crate::council::node::CouncilNode;
use crate::council::types::CouncilNodeInfo;
use crate::grill::port::PortAllocator;
use crate::grill::state::ContainerState;
use crate::grill::{Grill, InstanceId};
use crate::mustard::membership::MembershipSnapshot;
use crate::reporting::worker::CollectSnapshotRequest;

use super::BunError;
use super::loop_meter::LoopBranch;
use super::supervisor::{WorkloadInstance, WorkloadSupervisor};

// The loop's work, one concern per file. Each child module adds methods
// to `BunAgent` (or owns a type the loop drives); `run_loop` stays here.
mod adopted_placements;
mod app_stop;
mod attempt_faults;
mod commands;
mod consumer;
mod council_requests;
mod deploy_ops;
pub use deploy_ops::DeployHistory;
mod deploy_worker;
mod discovery_ownership;
mod discovery_recovery;
mod egress_ownership;
mod egress_resolution;
mod exec_deadline;
mod fault_coverage;
mod faults;
mod follow_ups;
mod health_checks;
mod identity;
mod identity_signing;
mod launch;
mod launch_evidence;
mod logs;
mod networking;
mod node_pressure_work;
mod off_loop_work;
mod orphans;
mod port_forward;
mod producer_release;
mod records;
mod report_news;
mod resource_faults;
mod restarts;
mod retirement;
mod routing;
mod runtime_inventory;
mod scale_in_place;
mod sidecar_health;
mod sidecars;
mod signal_faults;
mod startup_recovery;
mod state_sweep;
mod status;
mod status_snapshot;
mod trace;
mod volumes;
mod writer_leases;

use app_stop::{PendingStops, StopPurpose};
pub use commands::{
    AgentCommand, ApplyEvent, AttachedSession, FaultClearance, LogExecutionSelection,
};
pub use consumer::ConsumerUpdate;
use deploy_ops::{DeployOp, DeployOps, PreparedInstance, RollingInstance};
use deploy_worker::DeployWorker;
use discovery_ownership::{DiscoveryOwnership, JournalReference};
pub use exec_deadline::{MAX_EXEC_TIMEOUT, client_exec_wait, exec_timeout};
use faults::{InstalledNetworkFaults, NodeFaultFence};
use health_checks::{HealthGate, wait_instance_healthy};
pub use identity::workload_spiffe_uri;
use restarts::RestartRotation;
use runtime_inventory::{LOOP_RUNTIME_INVENTORY_TIMEOUT, RUNTIME_INVENTORY_TIMEOUT};
pub use status::{
    ApplyResult, ClusterInstanceStatus, CouncilMemberInfo, CouncilRole, CouncilStatus,
    CurrentResourceStatus, InstanceStatus, JobStatus, NodeStatus, SidecarState, SidecarStatus,
    council_role, council_status,
};
pub use status_snapshot::{StatusReader, StatusUnavailable};
use trace::MAX_CONCURRENT_TRACES;
#[cfg(all(feature = "ebpf", target_os = "linux"))]
use trace::backend_addresses;

/// Maximum time an init container may run before the deploy fails. Bounds the
/// init wait so a hung init can't hold its deploy indefinitely.
const INIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// How long an init container's state reads may go unanswered in a row
/// (`StateUnavailable`) before it counts as lost and the deploy fails
/// (#2293). A disk stall has held a process owner for 27 s (#1902); this is
/// twice that, with room to spare, as for a batch attempt's exit polls.
const INIT_READ_PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a deploy waits on each of its init containers.
#[derive(Debug, Clone, Copy)]
pub struct InitWait {
    /// The most an init container may run before the deploy fails.
    pub timeout: std::time::Duration,
    /// How long its state reads may go unanswered in a row before it
    /// counts as lost, within `timeout`.
    pub patience: std::time::Duration,
}

impl Default for InitWait {
    fn default() -> Self {
        Self {
            timeout: INIT_TIMEOUT,
            patience: INIT_READ_PATIENCE,
        }
    }
}

/// Most bytes of an init container's captured stderr carried into its failure.
/// Runc prints why it refused to start (an occupied cgroup, a missing binary)
/// in its last line or two, so a short tail says why without flooding logs.
const INIT_FAILURE_STDERR_BYTES: u64 = 400;

/// How many event-loop ticks (~1s each) between attempts to provision an
/// identity for a started instance that has none — frequent enough to heal
/// promptly, infrequent enough not to hammer an unreachable council.
const IDENTITY_RETRY_TICKS: u32 = 30;

/// How often the agent loop runs its periodic health tick when nothing else
/// is waiting.
const HEALTH_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The longest a steady stream of commands may hold off the health tick.
/// Probes, restarts and retirements stall for as long as it waits.
const HEALTH_TICK_STARVATION_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// How long shutdown waits for node-pressure helpers to stop: one helper's
/// two-second exit wait plus its cgroup removal, with room to spare.
const SHUTDOWN_PRESSURE_CLEAR: std::time::Duration = std::time::Duration::from_secs(5);

/// How long node shutdown may spend stopping instances gracefully, all told
/// (#2118). Each instance stops as an ordinary stop would (its pre-stop
/// command, its signal, its own `stop_grace`), every one at once, and
/// whatever still runs when this runs out is killed. Counted from the start
/// of shutdown, so it also covers reversing faults first.
///
/// Every systemd unit we ship gives Bun `TimeoutStopSec=30` before it is
/// killed itself (`KillMode=process`, so its workloads would be orphaned).
/// This budget plus two rounds of [`SHUTDOWN_KILL_BOUND`] leaves Bun 6 s of
/// that for the rest of its exit. A test checks every unit against it.
const SHUTDOWN_STOP_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// How long shutdown waits for its force-kills once a round's graceful time
/// is up. There are two rounds: apps, then their sidecars.
const SHUTDOWN_KILL_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// The most of the shutdown budget the sidecars' round keeps back for
/// itself when there are sidecars, so an app with a long grace can't leave
/// its log shipper no time at all. The old fixed shutdown grace.
const SHUTDOWN_SIDECAR_SHARE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long an ordinary stop waits for a container to exit after SIGTERM
/// before it escalates to SIGKILL (DEP6).
const STOP_GRACE_SECS: u64 = 10;

/// How long a status answer waits for the runtime's pids and exit codes.
/// runc answers both under the instance's lifecycle lock, which a slow create
/// or stop can hold for seconds; status then reports what it knows and marks
/// the rest `runtime_unknown`, rather than holding the agent loop.
const STATUS_RUNTIME_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// How long one turn may wait, all told, on runtime reads and other work
/// it can retry on a later turn (#351, stage 3). Every such await in a turn
/// shares this one deadline, measured from the turn's start, so a turn that
/// meets a slow runtime many times still ends well inside the 1 s turn
/// budget. What doesn't finish in time fails the step, and the tick, the
/// deploy worker or the caller tries again.
pub(crate) const TURN_RUNTIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a runtime read may take when no turn is running: during startup
/// adoption, which already gives each runtime inspection 10 s.
const OUTSIDE_TURN_RUNTIME_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

/// At most this many instances' runtime reads run at once for one status.
const STATUS_RUNTIME_READ_CONCURRENCY: usize = 8;

/// How long one health tick may keep starting pending restarts. A restart
/// whose old runtime can't be cleaned up yet costs a few hundred
/// milliseconds, and a node that lost every container has dozens of them.
/// Walking them all in one tick held every queued command for seconds; now a
/// tick stops starting new ones once this is spent, and the next tick picks
/// up where it left off.
const PENDING_RESTART_TICK_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// The longest one confirmed stop can take with the production grace, given
/// the runtime's `stop_confirmation_timeout`: a drain of up to one grace, the
/// stop request, the grace itself, then the force-kill and its exit check.
/// Callers that wait for a stop or retirement size their deadline from this.
pub fn stop_completion_bound(confirmation_timeout: std::time::Duration) -> std::time::Duration {
    std::time::Duration::from_secs(STOP_GRACE_SECS) * 2 + confirmation_timeout * 3
}

/// How much longer than [`stop_completion_bound`] retiring one of `spec`'s
/// instances may take (#1309): the whole `pre_stop` bound, the part of
/// `stop_grace` beyond the node's own grace, and a stop of each sidecar,
/// which follow the app one at a time. A `stop_grace` shorter than the
/// node's adds nothing: the bound never shrinks below the node's.
pub fn app_stop_allowance(
    spec: &crate::config::app::AppSpec,
    confirmation_timeout: std::time::Duration,
) -> std::time::Duration {
    let node_grace = std::time::Duration::from_secs(STOP_GRACE_SECS);
    let policy = crate::grill::stop::StopPolicy::from_app(spec);
    let pre_stop = policy
        .as_ref()
        .and_then(|policy| policy.pre_stop.as_ref())
        .map_or(std::time::Duration::ZERO, |pre_stop| pre_stop.timeout);
    let longer_grace = policy
        .as_ref()
        .and_then(|policy| policy.grace)
        .map_or(std::time::Duration::ZERO, |grace| {
            grace.saturating_sub(node_grace)
        });
    // A sidecar's stop: its state check, its pre-stop command, the signal
    // and its grace (the node's, or its own when longer), then the
    // force-kill and its exit check, each within one confirmation (#1315).
    let sidecars = spec
        .sidecar
        .iter()
        .map(|sidecar| {
            let policy = crate::grill::stop::StopPolicy::from_sidecar(sidecar);
            let pre_stop = policy
                .as_ref()
                .and_then(|policy| policy.pre_stop.as_ref())
                .map_or(std::time::Duration::ZERO, |pre_stop| pre_stop.timeout);
            let grace = policy
                .and_then(|policy| policy.grace)
                .map_or(node_grace, |grace| grace.max(node_grace));
            pre_stop
                .saturating_add(grace)
                .saturating_add(confirmation_timeout.saturating_mul(4))
        })
        .fold(
            std::time::Duration::ZERO,
            std::time::Duration::saturating_add,
        );
    // Once they're gone, one more ask releases the app's network (#1315).
    let release = if spec.sidecar.is_empty() {
        std::time::Duration::ZERO
    } else {
        confirmation_timeout
    };
    pre_stop
        .saturating_add(longer_grace)
        .saturating_add(sidecars)
        .saturating_add(release)
}

/// The longest Bun's own shutdown spends stopping its instances: the
/// graceful budget, then a kill round for the apps and one for their
/// sidecars. A harness that SIGTERMs Bun and kills it sooner cuts the
/// shutdown short and leaves workloads behind (#2118).
pub fn shutdown_completion_bound() -> std::time::Duration {
    SHUTDOWN_STOP_BUDGET + SHUTDOWN_KILL_BOUND * 2
}

/// Build a shared drain tracker for a new agent. The completion channel's
/// receiver is dropped because the retire path polls `wait_drained` rather
/// than consuming the notification stream.
fn new_shared_drains() -> crate::wrapper::draining::SharedDrains {
    let (complete_tx, _complete_rx) = mpsc::channel(64);
    crate::wrapper::draining::SharedDrains::new(crate::wrapper::draining::DrainTracker::new(
        complete_tx,
    ))
}

/// How one instance is stopped (#1121): the pre-stop command that runs
/// first, if any, and how long the workload then gets to exit before it's
/// killed. The stop signal itself travels in the instance's spec, where the
/// runtime reads it, so even a stop that never builds one of these (a Bun
/// shutdown) sends the app's own signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceStop {
    /// Time to exit after the stop signal before the force-kill.
    pub grace: std::time::Duration,
    /// Run inside the instance before the signal, within its own bound.
    pub pre_stop: Option<crate::grill::stop::PreStop>,
    /// The instance's sidecars, each with its own stop (#1315), stopped in
    /// turn once the instance's exit is confirmed (#1120).
    pub sidecars: Vec<(InstanceId, InstanceStop)>,
}

impl InstanceStop {
    /// The stop an instance declared in `policy`, with the caller's
    /// `default_grace` where it declares none.
    pub fn for_policy(
        policy: Option<&crate::grill::stop::StopPolicy>,
        default_grace: std::time::Duration,
    ) -> Self {
        Self {
            grace: policy
                .and_then(|policy| policy.grace)
                .unwrap_or(default_grace),
            pre_stop: policy.and_then(|policy| policy.pre_stop.clone()),
            sidecars: Vec::new(),
        }
    }

    /// The same stop, followed by stopping each of `sidecars` its own way
    /// (#1120, #1315).
    pub fn with_sidecars(mut self, sidecars: Vec<(InstanceId, InstanceStop)>) -> Self {
        self.sidecars = sidecars;
        self
    }
}

/// Route new ingress traffic away from `id` and wait until its in-flight
/// requests finish, or `drain_timeout` passes.
///
/// This sees only connections that come through this node's Wrapper. Other
/// nodes connect to the backend directly; a rolling retirement (#1355) and
/// an app leaving this node (#3221) wait for them separately, before the
/// stop.
async fn drain_instance(
    drains: &crate::wrapper::draining::SharedDrains,
    id: &InstanceId,
    drain_timeout: std::time::Duration,
) {
    let cmd = crate::wrapper::draining::DrainCommand {
        app_name: String::new(),
        instance_id: id.0.clone(),
        timeout: drain_timeout,
    };
    drains.start_drain(&cmd).await;
    drains.wait_drained(&id.0).await;
}

/// Stop one instance, requiring observed exit even after force-kill.
///
/// Four explicit steps, each with its own bound: the pre-stop command
/// (`stop.pre_stop`, within its timeout), the stop signal, the grace
/// (`stop.grace`) and, if the workload is still running, the force-kill and
/// its confirmation. The grace runs from the first ask for the stop signal.
/// A runtime that doesn't answer is asked again until the grace ends, each
/// ask waiting at most `confirmation_timeout`, and the exit is awaited only
/// for what's left of the grace (#1902). So the signal and the grace
/// together take at most the grace plus one `confirmation_timeout`. A
/// pre-stop command that fails, can't run or overruns costs at most its
/// bound: the signal and the kill still follow.
///
/// `confirmation_timeout` (`[runtime] stop_confirmation_timeout_secs`) bounds
/// the runtime's own work: accepting the stop request, accepting a kill, and
/// reporting exit after it.
///
/// Once the instance's exit is confirmed, its sidecars (`stop.sidecars`)
/// stop in turn, so a proxy or log shipper outlives the app it serves
/// (#1120).
pub async fn stop_runtime_instance<G: Grill>(
    grill: &G,
    id: &InstanceId,
    stop: &InstanceStop,
    confirmation_timeout: std::time::Duration,
) -> Result<(), BunError> {
    stop_instance_alone(grill, id, stop, confirmation_timeout).await?;
    if !stop.sidecars.is_empty() {
        sidecars::stop_sidecars(grill, &stop.sidecars, confirmation_timeout).await;
        sidecars::release_parent_network(grill, id, confirmation_timeout).await;
    }
    Ok(())
}

/// [`stop_runtime_instance`]'s four steps for the instance itself, and for
/// each of its sidecars in turn. A sidecar has no sidecars of its own, so
/// calling this, not `stop_runtime_instance`, keeps the future from
/// containing itself.
async fn stop_instance_alone<G: Grill>(
    grill: &G,
    id: &InstanceId,
    stop: &InstanceStop,
    confirmation_timeout: std::time::Duration,
) -> Result<(), BunError> {
    if let Some(pre_stop) = &stop.pre_stop {
        run_pre_stop(grill, id, pre_stop).await;
    }
    // `Instant + Duration` panics when the sum doesn't fit the clock
    // (#2378), so a grace too large to add gets the longest stop step.
    let now = tokio::time::Instant::now();
    let grace_ends = now
        .checked_add(stop.grace)
        .or_else(|| now.checked_add(crate::grill::stop::MAX_STOP_DURATION))
        .unwrap_or(now);
    let asked = ask_until_answered(grace_ends, |_left| async {
        tokio::time::timeout(confirmation_timeout, grill.stop(id))
            .await
            .map_err(|_| BunError::StopUnconfirmed {
                instance_id: id.clone(),
                reason: "graceful stop request timed out",
            })?
            .map_err(BunError::from)
    })
    .await;
    let signalled = match asked {
        // The runtime has no such instance: it never created it (a
        // reservation a failed deploy kept) or forgot it once it retired.
        // Nothing of it runs, so it's stopped (#3162).
        Err(BunError::Grill(crate::grill::GrillError::NotFound { .. })) => return Ok(()),
        asked => asked?,
    };
    // The grace started at the first ask, so a late answer leaves only
    // what's left of it, and a grace spent asking goes straight to the kill.
    let grace_left = grace_ends.saturating_duration_since(tokio::time::Instant::now());
    if signalled && observe_runtime_exit(grill, id, grace_left).await? {
        return Ok(());
    }
    kill_runtime_instance(grill, id, confirmation_timeout).await
}

/// Send a stop or kill request, asking again while the runtime answers
/// that it didn't get to it (`StopUnanswered`: a process owner stalled
/// past its request timeout, #1902), until `deadline`.
///
/// `send` gets the time left before `deadline`, so an ask can be capped to
/// it. No ask starts at or after `deadline`. `Ok(true)` once the runtime
/// answers, `Ok(false)` when `deadline` passed with no answer. Any other
/// error ends it at once. The runtime may have sent the signal before it
/// stalled, so a workload can see it twice; that beats failing a stop
/// while the workload is fine.
async fn ask_until_answered<F, Fut>(
    deadline: tokio::time::Instant,
    mut send: F,
) -> Result<bool, BunError>
where
    F: FnMut(std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = Result<(), BunError>>,
{
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match send(left).await {
            Ok(()) => return Ok(true),
            Err(BunError::Grill(crate::grill::GrillError::StopUnanswered { instance, reason })) => {
                crate::diag!(
                    "bun: {instance}: stop request got no answer ({reason}); asking again"
                );
            }
            Err(error) => return Err(error),
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        tokio::time::sleep(left.min(std::time::Duration::from_millis(100))).await;
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
    }
}

/// Run an instance's pre-stop command inside it, within its bound.
///
/// The outcome is only reported: a pre-stop command is a courtesy to the
/// workload, and a broken one must never keep an instance running. Dropping
/// the exec at the bound ends the command, as an exec timeout always has.
async fn run_pre_stop<G: Grill>(
    grill: &G,
    id: &InstanceId,
    pre_stop: &crate::grill::stop::PreStop,
) {
    match tokio::time::timeout(pre_stop.timeout, grill.exec(id, &pre_stop.command)).await {
        Ok(Ok(output)) if output.exit_code == 0 => {}
        Ok(Ok(output)) => crate::diag!(
            "bun: {id}: pre_stop exited with status {}; stopping anyway",
            output.exit_code
        ),
        Ok(Err(error)) => {
            crate::diag!("bun: {id}: pre_stop could not run: {error}; stopping anyway")
        }
        Err(_) => crate::diag!(
            "bun: {id}: pre_stop ran past its {}s bound; stopping anyway",
            pre_stop.timeout.as_secs()
        ),
    }
}

/// Preserve ownership until both force-kill and observed runtime exit succeed.
async fn kill_runtime_instance<G: Grill>(
    grill: &G,
    id: &InstanceId,
    confirmation_timeout: std::time::Duration,
) -> Result<(), BunError> {
    // Every ask shares one `confirmation_timeout`, so retries can't stretch
    // the kill past the bound callers size their deadlines from.
    let killed = ask_until_answered(
        tokio::time::Instant::now() + confirmation_timeout,
        |left| async move {
            tokio::time::timeout(left, grill.kill(id))
                .await
                .map_err(|_| BunError::StopUnconfirmed {
                    instance_id: id.clone(),
                    reason: "force-kill request timed out",
                })?
                .map_err(BunError::from)
        },
    )
    .await;
    let killed = match killed {
        // Nothing of an instance the runtime doesn't know is left to kill
        // (#3162), as `sidecars::kill_unless_forgotten` says for a sidecar.
        Err(BunError::Grill(crate::grill::GrillError::NotFound { .. })) => return Ok(()),
        killed => killed?,
    };
    if !killed {
        return Err(BunError::StopUnconfirmed {
            instance_id: id.clone(),
            reason: "the runtime never answered the force-kill request",
        });
    }
    if observe_runtime_exit(grill, id, confirmation_timeout).await? {
        return Ok(());
    }
    Err(BunError::StopUnconfirmed {
        instance_id: id.clone(),
        reason: "runtime did not confirm exit after force-kill",
    })
}

/// Bound the whole observation loop, including a stalled runtime query.
///
/// A runtime that can't say yet (`StateUnavailable`: a process owner busy
/// with another operation, a runtime command that timed out) is asked again,
/// like one that says the instance still runs. Any other error ends the
/// observation at once. So does `wait` running out, whichever answer came
/// last (#1898).
async fn observe_runtime_exit<G: Grill>(
    grill: &G,
    id: &InstanceId,
    wait: std::time::Duration,
) -> Result<bool, BunError> {
    let observation = async {
        loop {
            match grill.state(id).await {
                // An instance the runtime no longer knows has exited
                // (#3162): its retirement forgot it, or it never ran.
                Ok(ContainerState::Stopped) | Err(crate::grill::GrillError::NotFound { .. }) => {
                    return Ok::<(), BunError>(());
                }
                Ok(_) | Err(crate::grill::GrillError::StateUnavailable { .. }) => {}
                Err(error) => return Err(error.into()),
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    match tokio::time::timeout(wait, observation).await {
        Ok(result) => result.map(|()| true),
        Err(_) => Ok(false),
    }
}

/// Optional cluster subsystem references.
///
/// Holds communication channels to gossip, Raft, and reporting subsystems.
/// `None` when running in single-node mode (no cluster config).
pub struct ClusterHandle {
    /// Original node identity, available before council membership is established.
    pub local_node_id: crate::meat::NodeId,
    /// Membership snapshots from the gossip layer.
    pub membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    /// Raft metrics (if this node is a council member).
    pub raft_metrics_rx: Option<watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>>,
    /// Council node handle (if this node is a council member).
    pub council: Option<Arc<CouncilNode>>,
    /// Channel for receiving snapshot requests from the reporting worker.
    pub snapshot_rx: mpsc::Receiver<CollectSnapshotRequest>,
    /// Wakes the reporting worker when the agent has news the leader acts
    /// on, so it doesn't wait for the worker's next tick (#3374).
    pub report_wake: Arc<tokio::sync::Notify>,
    /// Master secret for unwrapping CA private keys during join/CSR operations.
    pub wrapping_ikm: Option<[u8; 32]>,
    /// Gossip + Raft transport blocklists (chaos partitions populate
    /// these to drop traffic to specific peers). Empty in tests that
    /// don't exercise partitions.
    pub partition_blocklists: PartitionBlocklists,
    /// Shared CRL used by the internal mTLS verifiers. bun's security refresh
    /// ticker updates it as `RevokeCertificate` entries replicate, so a
    /// revoked peer is refused on its next handshake without a restart.
    pub crl_handle: crate::sesame::mtls::CrlHandle,
}

/// The transport blocklists a chaos partition manipulates, plus the
/// gossip→raft port offset needed to derive a peer's Raft address from
/// its gossip address.
#[derive(Clone, Default)]
pub struct PartitionBlocklists {
    pub gossip: Option<Arc<tokio::sync::RwLock<std::collections::HashSet<std::net::SocketAddr>>>>,
    pub raft: Option<Arc<tokio::sync::RwLock<std::collections::HashSet<std::net::SocketAddr>>>>,
    /// raft_port - gossip_port, to map a peer's gossip addr → raft addr.
    pub raft_port_offset: i32,
    /// Shared all-transport gate used by reversible node-failure faults.
    pub node_gate: crate::smoker::node_fault::NodeTransportGate,
}

#[cfg(all(feature = "ebpf", target_os = "linux"))]
use super::egress_owners::{EgressBinding, PolicyPhase};

/// Test hook: an await on the loop that no mock stands behind (a
/// subprocess, the disk), which the starvation harness can slow down.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LoopStall {
    /// Every fsync'd state persist: job ledger, instance record, schedules,
    /// the discovery journal and the egress owners.
    Persist,
    /// Removing a retired instance's identity directory and record.
    ArtifactCleanup,
    /// The `nft -f -` subprocess that applies the perimeter ruleset.
    Firewall,
    /// A pre-start's DNS lookups for an egress allowlist. Whoever prepares
    /// the start does them now, off the loop (#419).
    EgressDns,
    /// Reading the runtime's launch inventory: the runc intent journal,
    /// one file per launch, which after a restart comes off a cold disk.
    /// Only counted; `MockGrill::set_inventory_delay` makes it slow.
    RuntimeInventory,
    /// Committing a verified upgrade: appending its history entry, pruning
    /// old binaries and removing the marker (#1381).
    UpgradeCommit,
    /// Writing an instance's adoption record, or removing a restarted
    /// instance's old one: an fsync each (#1853).
    RecordWrite,
    /// Writing a signed workload identity to its mount, an fsync per file.
    IdentityWrite,
    /// Starting an instance's log forwarder. Only counted: a step asked
    /// again must start one forwarder, not two.
    LogForwarder,
}

/// How long each [`LoopStall`] takes. Shared with the test through an `Arc`
/// because the agent moves into its task.
#[cfg(test)]
#[derive(Debug, Default)]
struct LoopStalls {
    delays: std::sync::Mutex<std::collections::HashMap<LoopStall, std::time::Duration>>,
    /// How many times each stall's await has been reached, slow or not.
    reached: std::sync::Mutex<std::collections::HashMap<LoopStall, usize>>,
    /// The same counts for the loop's turn in progress, and the most any
    /// one turn has reached.
    per_turn: std::sync::Mutex<StallsPerTurn>,
}

/// [`LoopStalls`]'s counts for a single turn.
#[cfg(test)]
#[derive(Debug, Default)]
struct StallsPerTurn {
    this_turn: std::collections::HashMap<LoopStall, usize>,
    most: std::collections::HashMap<LoopStall, usize>,
}

#[cfg(test)]
impl LoopStalls {
    fn set(&self, stall: LoopStall, delay: std::time::Duration) {
        if let Ok(mut stalls) = self.delays.lock() {
            stalls.insert(stall, delay);
        }
    }

    /// How many times `stall`'s await has been reached so far.
    fn reached(&self, stall: LoopStall) -> usize {
        self.reached
            .lock()
            .ok()
            .and_then(|reached| reached.get(&stall).copied())
            .unwrap_or(0)
    }

    /// The most times `stall`'s await has been reached in one loop turn.
    fn most_in_a_turn(&self, stall: LoopStall) -> usize {
        self.per_turn
            .lock()
            .ok()
            .and_then(|per_turn| per_turn.most.get(&stall).copied())
            .unwrap_or(0)
    }

    /// Start counting a new loop turn.
    fn begin_turn(&self) {
        if let Ok(mut per_turn) = self.per_turn.lock() {
            per_turn.this_turn.clear();
        }
    }

    /// Forget the turns counted so far, as the turn meter's reset does.
    fn reset_most_in_a_turn(&self) {
        if let Ok(mut per_turn) = self.per_turn.lock() {
            per_turn.most.clear();
        }
    }

    /// Wait out `stall`'s delay, if the test set one; `true` when it did.
    async fn hold(&self, stall: LoopStall) -> bool {
        let delay = self.reach(stall);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        delay.is_some()
    }

    /// Count `stall`'s await as reached now, and return the delay it is to
    /// wait out. Work the loop starts in a task is counted here, where the
    /// turn starts it: a turn past its deadline ends before the task first
    /// runs, and a count taken inside the task would land after the turn
    /// (#1625).
    fn reach(&self, stall: LoopStall) -> Option<std::time::Duration> {
        if let Ok(mut reached) = self.reached.lock() {
            *reached.entry(stall).or_default() += 1;
        }
        if let Ok(mut per_turn) = self.per_turn.lock() {
            let this_turn = {
                let count = per_turn.this_turn.entry(stall).or_default();
                *count += 1;
                *count
            };
            let most = per_turn.most.entry(stall).or_default();
            *most = (*most).max(this_turn);
        }
        self.delays
            .lock()
            .ok()
            .and_then(|stalls| stalls.get(&stall).copied())
    }
}

/// The forward-path isolation ruleset (`crate::firewall::isolation`) `nft`
/// holds, the task applying one, and the newest one waiting for it.
#[cfg(all(feature = "ebpf", target_os = "linux"))]
#[derive(Debug, Default)]
struct IsolationRules {
    applied: Option<String>,
    applying: Option<tokio::task::Id>,
    waiting: Option<String>,
}

/// The Bun agent. Generic over `G: Grill` so tests can inject mocks.
pub struct BunAgent<G: Grill> {
    supervisor: WorkloadSupervisor<G>,
    command_rx: mpsc::Receiver<AgentCommand>,
    shutdown: CancellationToken,
    /// Process-wide long-lived-task evidence shared with the API and reporter.
    readiness: Option<crate::bun::readiness::ReadinessTracker>,
    #[cfg(test)]
    egress_observation_count: std::sync::atomic::AtomicUsize,
    /// Times every turn of `run_loop` by branch; the metrics collector
    /// exports it as `bun_agent_loop_turn_seconds`.
    loop_meter: Arc<super::loop_meter::LoopTurnMeter>,
    #[cfg(test)]
    loop_stalls: Arc<LoopStalls>,
    /// Hard per-node concurrency bound for workload connectivity traces.
    trace_slots: std::sync::Arc<tokio::sync::Semaphore>,
    volumes_dir: PathBuf,
    /// Whether `volumes_dir` takes consistent cuts (#2114), read once when
    /// it's set: the capability report says so on every tick.
    volume_snapshots: bool,
    /// Where the cgroup v2 hierarchy is mounted: `/sys/fs/cgroup`, except in
    /// tests that stand a directory in for it.
    cgroup_mount: PathBuf,
    /// Which apps' volumes a snapshot operation owns right now.
    volume_maintenance: crate::bun::volume_maintenance::VolumeMaintenance,
    /// Test hook: an accepted restore waits here before touching the disk.
    #[cfg(test)]
    restore_pause: Option<std::sync::Arc<std::sync::Barrier>>,
    /// Test hook: a snapshot task waits here after it has answered, for
    /// as long as the test holds the write lock.
    #[cfg(test)]
    snapshot_answered_hold: Option<std::sync::Arc<tokio::sync::RwLock<()>>>,
    cluster: Option<ClusterHandle>,
    /// Immutable cluster identity used as every workload SPIFFE trust domain.
    trust_domain: String,
    /// Smoker fault registry — active faults on this node.
    fault_registry: crate::smoker::registry::FaultRegistry,
    /// Job and task-array attempts running on this node, shared with the
    /// task runtime that lists them, so faults can target them.
    live_attempts: Arc<crate::bun::live_attempts::LiveAttempts>,
    /// Kernel state this node has installed for its active network faults.
    network_faults: InstalledNetworkFaults,
    /// Smoker duration limits (`[smoker]`): default + maximum fault lifetime.
    smoker_config: crate::smoker::config::SmokerConfig,
    /// Node leaf lifetime this member signs joining nodes' certificates with
    /// (`[security] leaf_lifetime_override_secs`, else the one-year default).
    node_leaf_lifetime: std::time::Duration,
    /// Reference-counted node drains, independent from binary-upgrade drains.
    node_fault_fence: crate::smoker::reservation::NodeFaultFence,
    node_drain_gate: crate::smoker::node_fault::NodeDrainGate,
    /// Owned helper processes and cgroups for node-scoped capacity pressure.
    /// The node-pressure controller, which tasks lock to start and stop its
    /// helper off the loop.
    node_pressure: node_pressure_work::SharedPressure,
    /// eBPF program handle for writing fault maps (Linux + ebpf feature only).
    /// `None` on macOS or when eBPF is not loaded.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    onion_ebpf: Option<std::sync::Arc<tokio::sync::Mutex<crate::onion::ebpf::loader::OnionEbpf>>>,
    /// Egress enforcement state per instance with an allowlist: its cgroup
    /// id, the raw allow list, and the last-resolved destinations — so
    /// enforcement can be lifted on stop and the allowlist re-resolved as
    /// DNS changes (L16).
    #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
    egress_bindings: std::collections::HashMap<InstanceId, super::egress_owners::EgressBinding>,
    /// Block policy mutations until restart resolves an uncertain checkpoint write.
    #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
    egress_store_uncertain: bool,
    /// An egress owners checkpoint write that outlasted its turn (#1263).
    #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
    egress_write: Option<egress_ownership::EgressWrite>,
    /// Workloads fenced by the current live-enforcement incident. Kept after
    /// stop so the next capability report records what happened; cleared only
    /// after every required hook and pre-start guarantee recovers.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    egress_affected_workloads: std::collections::BTreeSet<(String, String)>,
    /// Ticks since the last egress re-resolution (the event loop runs at 1s).
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    egress_reresolve_ticks: u32,
    /// Kernel-truth sweep interval in seconds (`[ebpf] sweep_interval_secs`,
    /// 0 disables). The sweep reconciles external egress against original
    /// owners. Namespace retirement requires explicit source ownership.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    ebpf_sweep_interval_secs: u64,
    /// Ticks since the last kernel-truth sweep.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    ebpf_sweep_ticks: u64,
    /// `firewall_map` keys last written to the kernel, so the next reconcile
    /// deletes entries for departed cgroups (NET5). eBPF only.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    firewall_bpf_keys: std::collections::HashSet<crate::onion::types::FirewallKey>,
    /// `cgroup_namespace_map` keys (cgroup ids) last written, for the same
    /// reconcile-and-prune reason (NET5). eBPF only.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    cgroup_ns_bpf_keys: std::collections::HashSet<u64>,
    /// `destination_map` keys (real workload addresses) this node has
    /// written, so the reconcile deletes the departed ones. eBPF only.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    destination_bpf_keys: std::collections::HashSet<crate::onion::types::DestinationKey>,
    /// The values the reconcile last wrote to those three maps, so it writes
    /// only what changed (#1622). eBPF only.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    firewall_writes: crate::sesame::firewall::FirewallWrites,
    /// Task addresses and allowlists the delegated job runtimes hold, which
    /// the kernel reconciliation and sweep must keep. eBPF only.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    delegated_network: std::sync::Arc<crate::bun::task_namespace::DelegatedNetwork>,
    /// Forward-path isolation ruleset `nft` last applied, the task applying
    /// one, and the newest one waiting for it. eBPF only.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    isolation_rules: IsolationRules,
    /// The address workloads resolve names through (the node's DNS
    /// responder), which every egress allowlist implicitly permits on
    /// port 53. `None` when `[dns]` is off.
    workload_dns: Option<std::net::Ipv4Addr>,
    /// Onion service map: app names → VIPs + backends.
    service_map: crate::onion::service_map::ServiceMap,
    /// Exclusive publication checkpoint, or a fence after an uncertain write.
    discovery_ownership: DiscoveryOwnership,
    /// Enrolled transport used by the opt-in durable producer retirement gate.
    producer_release_client: Option<crate::cluster::producer::ProducerReleaseClient>,
    /// Forwards workload CSRs to the leader when this node isn't it.
    workload_csr_client: Option<crate::cluster::workload_identity::WorkloadCsrClient>,
    /// Producer release confirmations still waiting for the leader, keyed by
    /// the execution they would release. Dropping one aborts its request.
    producer_releases: std::collections::HashMap<
        crate::grill::RuntimeExecution,
        tokio_util::task::AbortOnDropHandle<
            Result<crate::cluster::producer::ProducerRelease, String>,
        >,
    >,
    /// Cluster-wide endpoint catalogue (12b.4), replicated from the leader.
    /// Overlaid onto the local `service_map` when publishing the DNS/routing
    /// snapshot so this node resolves services whose backends live elsewhere.
    /// Empty on a single node — the local map is then the whole picture.
    cluster_catalog: crate::onion::catalog::EndpointCatalog,
    /// Last confirmed catalogue generation; restart recovery must restore its durable fence.
    cluster_catalog_generation: Option<u64>,
    /// Publisher for service-map snapshots (DNS responder subscribes).
    service_map_tx: tokio::sync::watch::Sender<crate::onion::service_map::ServiceMap>,
    /// Publisher for the set of services under a Smoker `DnsNxdomain` fault.
    ///
    /// DNS lives in the userspace responder now (the in-kernel DNS eBPF
    /// object was never loaded), so the fault does too: we republish this on
    /// every apply/clear/expire and the responder returns NXDOMAIN for any
    /// service in the set. See [`crate::onion::dns::DnsFaultState`].
    dns_faults_tx: tokio::sync::watch::Sender<crate::onion::dns::DnsFaultState>,
    /// Wrapper routing table (shared with the proxy via `Arc<RwLock<_>>`).
    routing_table: std::sync::Arc<tokio::sync::RwLock<crate::wrapper::routing::RoutingTable>>,
    /// Ingress configs for deployed apps (app_name → IngressSpec).
    /// Ingress specs keyed by `(namespace, app_name)` so same-named apps
    /// in different namespaces route independently (D3/codex-M1).
    ingress_configs: std::collections::HashMap<(String, String), crate::config::app::IngressSpec>,
    cluster_ingress_configs:
        std::collections::HashMap<(String, String), crate::config::app::IngressSpec>,
    /// A local change awaits in-place republication of the consumer view.
    consumer_view_stale: bool,
    /// The consumer synchronisation part of the way through its steps, and
    /// the leader answer waiting behind it (#505).
    consumer_syncs: consumer::ConsumerSyncs,
    /// Leader-acknowledged receipts waiting for the journal to forget them
    /// (#1340).
    receipt_confirmations: consumer::ReceiptConfirmations,
    /// While the view lease has lapsed, the local-only view installed in
    /// place of the last publication: this node's own backends and nothing
    /// else. `None` while the published view is the whole cluster's.
    lapsed_view: Option<Vec<crate::onion::types::ServiceEntry>>,
    /// Stopped instances retired by a finished rollout whose addresses still
    /// wait for other nodes to confirm the withdrawal. The loop releases them.
    deferred_retirements: std::collections::HashSet<InstanceId>,
    /// How long this node may keep routing with its published cluster view
    /// (shared with Wrapper, mirrored into the kernel's `view_lease_map`).
    view_lease: std::sync::Arc<crate::onion::lease::ViewLease>,
    /// Journal to reopen after a discovery write whose outcome is unknown,
    /// and whether it had been recovered from an earlier process.
    discovery_reopen: Option<(std::path::PathBuf, bool)>,
    /// Services whose retirement removed their allocation in a journal
    /// write that outlasted its turn; the stop's next ask finds them
    /// retired (#1263).
    retired_discovery_services: std::collections::HashSet<crate::onion::service_id::ServiceId>,
    /// Perimeter firewall config. Disabled in rootless mode.
    perimeter_config: crate::firewall::rules::PerimeterConfig,
    /// The perimeter's `published` set, following the port allocator. Every
    /// launch covers its host port here before the runtime creates it
    /// (#2537).
    published_ports: crate::firewall::published::PublishedPorts,
    /// Last applied cluster-node set, join windows and published ports for
    /// firewall reconciliation. `None` until the first apply, so a standalone node
    /// (empty set) still gets the firewall; comparing the set (not a count)
    /// catches node swaps (M18).
    last_firewall_inputs: Option<crate::firewall::rules::PerimeterInputs>,
    /// The cluster's declared failover addresses, as the holder loop last
    /// heard them from the leader (#2109). The perimeter lets them answer
    /// on the ingress ports only.
    failover_addresses:
        Option<tokio::sync::watch::Receiver<std::collections::BTreeSet<std::net::IpAddr>>>,
    /// The failover address holder loop's handle (#2109): an upgrade whose
    /// exec fails lets the node hold addresses again.
    address_handover: Option<crate::bun::addresses::HandoverHandle>,
    /// Addresses let through the perimeter for a while to enrol (G2).
    join_windows: crate::firewall::rules::JoinWindows,
    /// Deploy history (shared with API for query access).
    pub(crate) deploy_history: Arc<tokio::sync::RwLock<DeployHistory>>,
    /// Real apply-worker activity and bounded terminal outcomes for the API.
    deploy_operations: crate::bun::deploy_operations::DeployOperationTracker,
    /// Initialisers whose runtime must retire before parent policy and records.
    initialisers: std::collections::HashMap<InstanceId, std::collections::HashSet<InstanceId>>,
    /// Each instance's sidecars, which stop after it and retire with it,
    /// and their restarts (#1120).
    sidecars: sidecars::Sidecars,
    /// The one writer of the sidecars' adoption records, so they land in
    /// the order the loop asked for them (#2336).
    sidecar_records: sidecars::SidecarRecordWriter,
    /// The runtime generation each parent's initialisers last launched, so
    /// the parent's retirement can forget exactly those journals and never
    /// a successor's under the same identity (#850).
    initialiser_generations: std::collections::HashMap<
        InstanceId,
        std::collections::HashMap<InstanceId, crate::grill::RuntimeGeneration>,
    >,
    /// Captured before startup; a recovered runtime hold needs original discovery
    /// reconciliation rather than an empty in-memory map authorising release.
    /// Original executions awaiting cluster cleanup after the API becomes available.
    startup_retirements: std::collections::VecDeque<crate::grill::RuntimeLaunch>,
    /// Keep admission fenced until empty-allocation retirement also succeeds.
    startup_cleanup_pending: bool,
    network_references:
        std::collections::HashMap<InstanceId, crate::grill::runc_intent::NetworkReference>,
    /// References the runtime has confirmed released whose retirement hasn't
    /// finished yet: the journal write that forgets one can outlast its turn,
    /// and the retirement's next ask mustn't release it again (#1620).
    released_network_references:
        std::collections::HashMap<InstanceId, crate::grill::runc_intent::NetworkReference>,
    /// Since when each starting instance has waited for a network slot
    /// whose earlier owner is released but not yet forgotten by the
    /// discovery journal, and for which reference: another generation, or
    /// another slot, begins a wait of its own (#3528).
    slot_release_waits: std::collections::HashMap<
        InstanceId,
        (
            crate::grill::runc_intent::NetworkReference,
            tokio::time::Instant,
        ),
    >,
    /// How long such a start waits before it is refused.
    slot_release_patience: std::time::Duration,
    /// The generation each local instance's launch ran, for the discovery
    /// journal, as whoever started it read it from the runtime (#419).
    /// Launches that hold their address have none.
    launch_executions: std::collections::HashMap<InstanceId, crate::grill::RuntimeGeneration>,
    /// The execution each local instance's state report last named, from a
    /// complete inventory read or from whoever launched it. A report whose
    /// inventory read misses its deadline reuses it rather than naming no
    /// execution, which the leader would treat as a retired producer (#1855).
    reported_executions: std::collections::HashMap<InstanceId, crate::grill::RuntimeExecution>,
    /// Pre-created network namespace paths for instances (Linux + runc only).
    /// When present, the namespace path is passed to `generate_oci_spec` so
    /// the container joins the pre-created namespace instead of creating one.
    netns_paths: std::collections::HashMap<InstanceId, std::path::PathBuf>,
    /// Deployed app specs, keyed by (app_name, namespace). Stored so the
    /// Brioche UI can display environment variables with encrypted values
    /// masked as `[encrypted]`.
    deployed_specs: std::collections::HashMap<(String, String), AppSpec>,
    /// Orders the on-disk copies of `deployed_specs` a restarted Bun adopts
    /// from (#2802).
    app_spec_writes: records::AppSpecWrites,
    /// Apps whose last admission here failed because the execution budget
    /// had no room (job leases may hold it), keyed by (app_name, namespace),
    /// with the replica ordinals the admission tried to start. Every state
    /// report carries them, so the leader places those replicas elsewhere
    /// instead of holding them (#971). An entry stays until an admission of
    /// that app succeeds here or the app is stopped or retired here: a
    /// deploy backs off for minutes between attempts, and the refusal must
    /// not lapse in between (#967).
    capacity_refusals: std::collections::HashMap<(String, String), Vec<u32>>,
    /// Per app, keyed by (app_name, namespace): the instances still running
    /// another version than the app's recorded spec, because a rollout
    /// stopped partway and kept its healthy replacements beside them, or
    /// because their adoption records say so after a restart (#2610). A
    /// share change never keeps one in place: the deploy rolls it. An app's
    /// marks go when a rollout or a fresh deploy completes and when the app
    /// is stopped or retired here, so a reused instance id starts clean.
    outdated_instances:
        std::collections::HashMap<(String, String), std::collections::HashSet<InstanceId>>,
    /// The app versions this node's placement reconciler last finished
    /// deploying, as it last told the agent. State reports carry them so the
    /// leader can release a rollout node by node (#692).
    converged_rollouts: Vec<crate::reporting::types::RolloutReport>,
    /// What the reporting worker was already woken for (#3374).
    report_news: report_news::ReportNews,
    /// Monotonic counter tagging each rolling-redeploy's new instance IDs.
    /// A wall-clock generation collided when two redeploys landed in the
    /// same second; reservations advance beyond both this counter and all restored owners.
    next_deploy_gen: u64,
    /// Sink for container log lines. When set, each started instance spawns a
    /// forwarder that streams its output here (drained into the LogStore).
    log_tx: Option<mpsc::Sender<crate::ketchup::types::LogRecord>>,
    /// Where the log store's checkpoint says each capture file was read up
    /// to when Bun started. Forwarders resume there instead of byte 0 (#308).
    capture_offsets: Arc<crate::ketchup::types::CaptureOffsets>,
    /// Bounded lifecycle event history shared with the API.
    events: Option<Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
    /// Schedulable CPU capacity (system total minus `[resources]`
    /// reserved), reported to the cluster. Zero until the binary sets it.
    capacity_cpu_millicores: u32,
    /// Schedulable memory capacity, reported to the cluster.
    capacity_memory_mb: u32,
    /// Image trust policy. When `require_signatures` is set, deploys of
    /// Pickle-hosted images are gated on a valid signature. Defaults to
    /// permissive so single-node / untrusted setups are unaffected.
    trust_policy: crate::config::node::TrustPolicySection,
    /// Where cosign signatures for upstream rules with `require_signatures`
    /// are read from. `None` until Bun sets one (its runtime pulls images);
    /// a signature check without one refuses the image.
    signature_source: Option<crate::pickle::cosign::SignatureSource>,
    /// Directory for on-disk instance records ({data_dir}/instances).
    /// When set, started instances are recorded so a future bun (after a
    /// crash restart or a self-upgrade exec) can adopt them instead of
    /// restarting them. `None` disables recording and adoption.
    records_dir: Option<PathBuf>,
    /// Self-upgrade manager. `None` when upgrades are not configured
    /// (upgrade commands then answer with an error).
    upgrade: Option<crate::upgrade::manager::UpgradeManager>,
    /// Set while an upgrade is staged/executing: new deploys are refused,
    /// running workloads are untouched.
    draining: Arc<std::sync::atomic::AtomicBool>,
    /// Ticks since the last attempt to provision identities for started
    /// instances that have none (see `IDENTITY_RETRY_TICKS`).
    identity_retry_ticks: u32,
    /// When each instance whose `ca.pem` the council no longer gives may be
    /// renewed for it (#2758).
    bundle_renewals: identity::BundleRenewals,
    /// Sender cloned into each spawned deploy task so it can ask the loop to
    /// perform its authoritative `&mut self` steps (DEP4/codex-M3).
    deploy_ops_tx: mpsc::Sender<DeployOp>,
    /// Receiver the command loop drains to apply those deploy ops. Paired with
    /// `deploy_ops_tx`; kept here so `run` can `select!` on it.
    deploy_ops_rx: mpsc::Receiver<DeployOp>,
    /// At most one outstanding health probe per instance identity.
    health_inflight: std::collections::HashSet<InstanceId>,
    /// Shared drain tracker (DEP5). Handed to the Wrapper proxy so in-flight
    /// requests to a retiring backend are counted; the retire path starts a
    /// drain and waits for it to finish (or time out) before killing the
    /// old container.
    drains: crate::wrapper::draining::SharedDrains,
    /// Per-step deadline for the runtime to confirm a stop or force-kill
    /// (`[runtime] stop_confirmation_timeout_secs`).
    stop_confirmation_timeout: std::time::Duration,
    /// The `[secret_providers.*]` this node runs for `PROVIDER[...]` env
    /// values, resolved off the loop just before a launch (#1123).
    secret_providers: crate::sesame::secret_provider::SecretProviders,
    /// How long an ordinary stop waits after SIGTERM before SIGKILL.
    /// `STOP_GRACE_SECS` unless a test shortens it with `set_stop_grace`.
    stop_grace: std::time::Duration,
    /// How long a deploy waits on each init container, and on its runtime
    /// to answer about one. [`InitWait::default`] unless a test shortens it.
    init_wait: InitWait,
    /// How long node shutdown may spend stopping instances gracefully:
    /// `SHUTDOWN_STOP_BUDGET` unless a test shortens it.
    shutdown_budget: std::time::Duration,
    /// Operator stops and retirements whose exit is still being awaited.
    pending_stops: PendingStops,
    /// Their exit waits, off the command loop so a workload that ignores
    /// SIGTERM can't stall every other command for its grace.
    stop_waits: tokio::task::JoinSet<Result<(), BunError>>,
    /// Where the last budget-bounded restart tick stopped, so the next one
    /// carries on from there instead of retrying the same few.
    restart_rotation: RestartRotation,
    /// Instances whose restart waits for a writer lease (#3351), with when
    /// each was created, so the wait is recorded once, not every tick. A
    /// note is the instance's own: a later instance under the same name
    /// records its wait too.
    writer_lease_waits: std::collections::HashMap<InstanceId, Instant>,
    /// Workload identity signings in flight, by the task running each.
    identity_signings: identity_signing::IdentitySignings,
    /// Those tasks. A follower's CSR waits on the leader for up to ten
    /// seconds, which must not stall every other command.
    identity_signing_tasks: tokio::task::JoinSet<identity_signing::IdentityTaskOutput>,
    /// Apps adopted at startup and the spec their instances were launched
    /// from, until this agent deploys them again.
    adopted_apps: adopted_placements::AdoptedApps,
    /// What the loop knew at the end of its last turn, for status readers
    /// that must not queue behind it.
    status_tx: watch::Sender<Arc<status_snapshot::StatusSnapshot>>,
    /// The health tick's runtime state reads, at most one sweep at a time.
    state_sweeps: tokio::task::JoinSet<state_sweep::StateSweep>,
    /// Reads the last sweep was still waiting for at its deadline, for the
    /// next sweep to collect instead of asking again (#2085).
    unfinished_state_reads: state_sweep::UnfinishedReads,
    /// Restarts with a runtime step in flight, by instance.
    restarts: restarts::Restarts,
    /// Those steps' tasks.
    restart_steps: tokio::task::JoinSet<restarts::StepResult>,
    /// Work a turn spawned and finishes when it reports back.
    follow_ups: tokio::task::JoinSet<follow_ups::FollowUp>,
    /// The upgrade or rollback preparing its binary, and its task, if one is.
    upgrade_preparing: Option<(follow_ups::UpgradeKind, tokio::task::Id)>,
    /// The task applying the perimeter ruleset with `nft`, if one is.
    firewall_applying: Option<tokio::task::Id>,
    /// When the turn in progress must stop waiting on work it can retry.
    turn_deadline: Option<tokio::time::Instant>,
    /// Whether the namespace-firewall maps missed a sync (a runtime that
    /// didn't name a workload's cgroup in time), so the tick retries it.
    namespace_firewall_stale: bool,
    /// The task re-resolving egress allowlists, if one is.
    #[cfg_attr(not(all(feature = "ebpf", target_os = "linux")), allow(dead_code))]
    egress_resolving: Option<tokio::task::Id>,
    /// Disk cleanup and provisioning running in tasks, which a later turn
    /// collects.
    off_loop_work: off_loop_work::OffLoopWork,
    /// Retirement's reads of a network reference, likewise (#387).
    network_reference_reads:
        off_loop_work::OffLoopWork<Option<crate::grill::runc_intent::NetworkReference>>,
    /// This node's `[ingress] max_request_body_bytes`, when its ingress is
    /// enabled: the most any route's `max_request_body` gets here (#1215).
    ingress_body_cap: Option<u64>,
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    async fn record_event(
        &self,
        kind: crate::bun::events::EventKind,
        severity: crate::bun::events::EventSeverity,
        app: Option<String>,
        namespace: Option<String>,
        message: String,
    ) {
        let Some(events) = &self.events else { return };
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        events
            .write()
            .await
            .record(timestamp, kind, severity, app, namespace, None, message);
    }

    /// Record an event that carries a decision's rule and evidence.
    async fn record_decision(
        &self,
        kind: crate::bun::events::EventKind,
        severity: crate::bun::events::EventSeverity,
        app: Option<String>,
        namespace: Option<String>,
        message: String,
        decision: crate::bun::decisions::Decision,
    ) {
        let Some(events) = &self.events else { return };
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        events.write().await.record_with_details(
            timestamp,
            kind,
            severity,
            app,
            namespace,
            None,
            message,
            decision.into_details(),
        );
    }

    /// Create a new agent in single-node mode (no cluster).
    pub fn new(
        grill: G,
        port_allocator: PortAllocator,
        command_rx: mpsc::Receiver<AgentCommand>,
        shutdown: CancellationToken,
    ) -> Self {
        // Deploy tasks drive their authoritative steps back through this
        // channel; the loop drains it in `run` (DEP4/codex-M3).
        let (deploy_ops_tx, deploy_ops_rx) = mpsc::channel(256);
        let published_ports = crate::firewall::published::PublishedPorts::new(
            port_allocator.clone(),
            crate::firewall::published::Nft::default(),
        );
        Self {
            supervisor: WorkloadSupervisor::new(grill, port_allocator),
            command_rx,
            shutdown,
            readiness: None,
            #[cfg(test)]
            egress_observation_count: std::sync::atomic::AtomicUsize::new(0),
            loop_meter: Arc::default(),
            #[cfg(test)]
            loop_stalls: Arc::default(),
            trace_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TRACES)),
            volumes_dir: crate::config::node::StorageSection::default().volumes,
            volume_snapshots: false,
            cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
            volume_maintenance: Default::default(),
            #[cfg(test)]
            restore_pause: None,
            #[cfg(test)]
            snapshot_answered_hold: None,
            cluster: None,
            trust_domain: "default".to_string(),
            fault_registry: crate::smoker::registry::FaultRegistry::new(),
            live_attempts: crate::bun::live_attempts::LiveAttempts::new(),
            network_faults: InstalledNetworkFaults::default(),
            smoker_config: crate::smoker::config::SmokerConfig::default(),
            node_leaf_lifetime: crate::sesame::ca::NODE_LEAF_LIFETIME,
            stop_confirmation_timeout: crate::config::node::RuntimeSection::default()
                .stop_confirmation_timeout(),
            secret_providers: Default::default(),
            node_fault_fence: crate::smoker::reservation::NodeFaultFence::default(),
            node_drain_gate: crate::smoker::node_fault::NodeDrainGate::new(),
            node_pressure: Default::default(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            onion_ebpf: None,
            #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
            egress_bindings: std::collections::HashMap::new(),
            #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
            egress_store_uncertain: false,
            #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
            egress_write: None,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            egress_affected_workloads: std::collections::BTreeSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            egress_reresolve_ticks: 0,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            ebpf_sweep_interval_secs: 60,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            ebpf_sweep_ticks: 0,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            firewall_bpf_keys: std::collections::HashSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            cgroup_ns_bpf_keys: std::collections::HashSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            destination_bpf_keys: std::collections::HashSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            firewall_writes: Default::default(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            delegated_network: Default::default(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            isolation_rules: Default::default(),
            workload_dns: None,
            service_map: crate::onion::service_map::ServiceMap::new(),
            discovery_ownership: DiscoveryOwnership::default(),
            producer_release_client: None,
            workload_csr_client: None,
            producer_releases: std::collections::HashMap::new(),
            cluster_catalog: crate::onion::catalog::EndpointCatalog::new(),
            cluster_catalog_generation: None,
            service_map_tx: tokio::sync::watch::channel(
                crate::onion::service_map::ServiceMap::new(),
            )
            .0,
            dns_faults_tx: tokio::sync::watch::channel(crate::onion::dns::DnsFaultState::default())
                .0,
            routing_table: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::wrapper::routing::RoutingTable::new(),
            )),
            ingress_configs: std::collections::HashMap::new(),
            cluster_ingress_configs: std::collections::HashMap::new(),
            consumer_view_stale: false,
            consumer_syncs: Default::default(),
            receipt_confirmations: Default::default(),
            lapsed_view: None,
            deferred_retirements: Default::default(),
            view_lease: Default::default(),
            discovery_reopen: None,
            retired_discovery_services: std::collections::HashSet::new(),
            // Single-node mode: no nftables needed (no cluster ports to protect)
            perimeter_config: crate::firewall::rules::PerimeterConfig {
                enabled: false,
                ..Default::default()
            },
            published_ports,
            last_firewall_inputs: None,
            failover_addresses: None,
            address_handover: None,
            join_windows: Default::default(),
            deploy_history: Arc::new(tokio::sync::RwLock::new(DeployHistory::default())),
            deploy_operations: crate::bun::deploy_operations::DeployOperationTracker::default(),
            initialisers: std::collections::HashMap::new(),
            sidecars: sidecars::Sidecars::default(),
            sidecar_records: sidecars::SidecarRecordWriter::default(),
            initialiser_generations: std::collections::HashMap::new(),
            startup_retirements: Default::default(),
            startup_cleanup_pending: false,
            network_references: std::collections::HashMap::new(),
            released_network_references: std::collections::HashMap::new(),
            slot_release_waits: std::collections::HashMap::new(),
            slot_release_patience: discovery_ownership::SLOT_RELEASE_PATIENCE,
            launch_executions: std::collections::HashMap::new(),
            reported_executions: std::collections::HashMap::new(),
            netns_paths: std::collections::HashMap::new(),
            deployed_specs: std::collections::HashMap::new(),
            app_spec_writes: records::AppSpecWrites::default(),
            capacity_refusals: std::collections::HashMap::new(),
            outdated_instances: std::collections::HashMap::new(),
            converged_rollouts: Vec::new(),
            report_news: Default::default(),
            next_deploy_gen: 1,
            log_tx: None,
            capture_offsets: Arc::default(),
            events: None,
            capacity_cpu_millicores: 0,
            capacity_memory_mb: 0,
            trust_policy: crate::config::node::TrustPolicySection::default(),
            signature_source: None,
            records_dir: None,
            upgrade: None,
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            identity_retry_ticks: 0,
            bundle_renewals: identity::BundleRenewals::new(identity::BUNDLE_RENEWAL_SPREAD),
            deploy_ops_tx,
            deploy_ops_rx,
            health_inflight: std::collections::HashSet::new(),
            drains: new_shared_drains(),
            stop_grace: std::time::Duration::from_secs(STOP_GRACE_SECS),
            init_wait: InitWait::default(),
            shutdown_budget: SHUTDOWN_STOP_BUDGET,
            pending_stops: PendingStops::new(),
            stop_waits: tokio::task::JoinSet::new(),
            restart_rotation: RestartRotation::default(),
            writer_lease_waits: std::collections::HashMap::new(),
            identity_signings: identity_signing::IdentitySignings::new(),
            identity_signing_tasks: tokio::task::JoinSet::new(),
            status_tx: watch::Sender::new(Arc::new(status_snapshot::StatusSnapshot::unpublished())),
            state_sweeps: tokio::task::JoinSet::new(),
            unfinished_state_reads: state_sweep::UnfinishedReads::new(),
            restarts: restarts::Restarts::new(),
            restart_steps: tokio::task::JoinSet::new(),
            follow_ups: tokio::task::JoinSet::new(),
            upgrade_preparing: None,
            firewall_applying: None,
            turn_deadline: None,
            namespace_firewall_stale: false,
            off_loop_work: off_loop_work::OffLoopWork::default(),
            network_reference_reads: off_loop_work::OffLoopWork::default(),
            ingress_body_cap: None,
            egress_resolving: None,
            adopted_apps: adopted_placements::AdoptedApps::new(),
        }
    }

    /// Create a new agent with cluster subsystem handles.
    pub fn with_cluster(
        grill: G,
        port_allocator: PortAllocator,
        command_rx: mpsc::Receiver<AgentCommand>,
        shutdown: CancellationToken,
        cluster: ClusterHandle,
        trust_domain: String,
    ) -> Self {
        let (deploy_ops_tx, deploy_ops_rx) = mpsc::channel(256);
        // The perimeter's set follows the allocator, so it closes exactly
        // the host ports Bun hands out.
        let published_ports = crate::firewall::published::PublishedPorts::new(
            port_allocator.clone(),
            crate::firewall::published::Nft::default(),
        );
        #[cfg(target_os = "linux")]
        published_ports.set_enabled(!crate::grill::rootless::is_rootless());
        Self {
            supervisor: WorkloadSupervisor::new(grill, port_allocator),
            command_rx,
            shutdown,
            readiness: None,
            #[cfg(test)]
            egress_observation_count: std::sync::atomic::AtomicUsize::new(0),
            loop_meter: Arc::default(),
            #[cfg(test)]
            loop_stalls: Arc::default(),
            trace_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TRACES)),
            volumes_dir: crate::config::node::StorageSection::default().volumes,
            volume_snapshots: false,
            cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
            volume_maintenance: Default::default(),
            #[cfg(test)]
            restore_pause: None,
            #[cfg(test)]
            snapshot_answered_hold: None,
            cluster: Some(cluster),
            trust_domain,
            fault_registry: crate::smoker::registry::FaultRegistry::new(),
            live_attempts: crate::bun::live_attempts::LiveAttempts::new(),
            network_faults: InstalledNetworkFaults::default(),
            smoker_config: crate::smoker::config::SmokerConfig::default(),
            node_leaf_lifetime: crate::sesame::ca::NODE_LEAF_LIFETIME,
            stop_confirmation_timeout: crate::config::node::RuntimeSection::default()
                .stop_confirmation_timeout(),
            secret_providers: Default::default(),
            node_fault_fence: crate::smoker::reservation::NodeFaultFence::default(),
            node_drain_gate: crate::smoker::node_fault::NodeDrainGate::new(),
            node_pressure: Default::default(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            onion_ebpf: None,
            #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
            egress_bindings: std::collections::HashMap::new(),
            #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
            egress_store_uncertain: false,
            #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
            egress_write: None,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            egress_affected_workloads: std::collections::BTreeSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            egress_reresolve_ticks: 0,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            ebpf_sweep_interval_secs: 60,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            ebpf_sweep_ticks: 0,
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            firewall_bpf_keys: std::collections::HashSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            cgroup_ns_bpf_keys: std::collections::HashSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            destination_bpf_keys: std::collections::HashSet::new(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            firewall_writes: Default::default(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            delegated_network: Default::default(),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            isolation_rules: Default::default(),
            workload_dns: None,
            service_map: crate::onion::service_map::ServiceMap::new(),
            discovery_ownership: DiscoveryOwnership::default(),
            producer_release_client: None,
            workload_csr_client: None,
            producer_releases: std::collections::HashMap::new(),
            cluster_catalog: crate::onion::catalog::EndpointCatalog::new(),
            cluster_catalog_generation: None,
            service_map_tx: tokio::sync::watch::channel(
                crate::onion::service_map::ServiceMap::new(),
            )
            .0,
            dns_faults_tx: tokio::sync::watch::channel(crate::onion::dns::DnsFaultState::default())
                .0,
            // Until the cluster's first view lands, a host this node has no
            // route for may still be served elsewhere: answer 503, not 404
            // (#3213).
            routing_table: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::wrapper::routing::RoutingTable::awaiting_cluster_view(),
            )),
            ingress_configs: std::collections::HashMap::new(),
            cluster_ingress_configs: std::collections::HashMap::new(),
            consumer_view_stale: false,
            consumer_syncs: Default::default(),
            receipt_confirmations: Default::default(),
            lapsed_view: None,
            deferred_retirements: Default::default(),
            view_lease: Default::default(),
            discovery_reopen: None,
            retired_discovery_services: std::collections::HashSet::new(),
            #[cfg(target_os = "linux")]
            perimeter_config: if crate::grill::rootless::is_rootless() {
                crate::firewall::rules::PerimeterConfig::for_rootless()
            } else {
                crate::firewall::rules::PerimeterConfig::default()
            },
            #[cfg(not(target_os = "linux"))]
            perimeter_config: crate::firewall::rules::PerimeterConfig {
                enabled: false,
                ..Default::default()
            },
            published_ports,
            last_firewall_inputs: None,
            failover_addresses: None,
            address_handover: None,
            join_windows: Default::default(),
            deploy_history: Arc::new(tokio::sync::RwLock::new(DeployHistory::default())),
            deploy_operations: crate::bun::deploy_operations::DeployOperationTracker::default(),
            initialisers: std::collections::HashMap::new(),
            sidecars: sidecars::Sidecars::default(),
            sidecar_records: sidecars::SidecarRecordWriter::default(),
            initialiser_generations: std::collections::HashMap::new(),
            startup_retirements: Default::default(),
            startup_cleanup_pending: false,
            network_references: std::collections::HashMap::new(),
            released_network_references: std::collections::HashMap::new(),
            slot_release_waits: std::collections::HashMap::new(),
            slot_release_patience: discovery_ownership::SLOT_RELEASE_PATIENCE,
            launch_executions: std::collections::HashMap::new(),
            reported_executions: std::collections::HashMap::new(),
            netns_paths: std::collections::HashMap::new(),
            deployed_specs: std::collections::HashMap::new(),
            app_spec_writes: records::AppSpecWrites::default(),
            capacity_refusals: std::collections::HashMap::new(),
            outdated_instances: std::collections::HashMap::new(),
            converged_rollouts: Vec::new(),
            report_news: Default::default(),
            next_deploy_gen: 1,
            log_tx: None,
            capture_offsets: Arc::default(),
            events: None,
            capacity_cpu_millicores: 0,
            capacity_memory_mb: 0,
            trust_policy: crate::config::node::TrustPolicySection::default(),
            signature_source: None,
            records_dir: None,
            upgrade: None,
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            identity_retry_ticks: 0,
            bundle_renewals: identity::BundleRenewals::new(identity::BUNDLE_RENEWAL_SPREAD),
            deploy_ops_tx,
            deploy_ops_rx,
            health_inflight: std::collections::HashSet::new(),
            drains: new_shared_drains(),
            stop_grace: std::time::Duration::from_secs(STOP_GRACE_SECS),
            init_wait: InitWait::default(),
            shutdown_budget: SHUTDOWN_STOP_BUDGET,
            pending_stops: PendingStops::new(),
            stop_waits: tokio::task::JoinSet::new(),
            restart_rotation: RestartRotation::default(),
            writer_lease_waits: std::collections::HashMap::new(),
            identity_signings: identity_signing::IdentitySignings::new(),
            identity_signing_tasks: tokio::task::JoinSet::new(),
            status_tx: watch::Sender::new(Arc::new(status_snapshot::StatusSnapshot::unpublished())),
            state_sweeps: tokio::task::JoinSet::new(),
            unfinished_state_reads: state_sweep::UnfinishedReads::new(),
            restarts: restarts::Restarts::new(),
            restart_steps: tokio::task::JoinSet::new(),
            follow_ups: tokio::task::JoinSet::new(),
            upgrade_preparing: None,
            firewall_applying: None,
            turn_deadline: None,
            namespace_firewall_stale: false,
            off_loop_work: off_loop_work::OffLoopWork::default(),
            network_reference_reads: off_loop_work::OffLoopWork::default(),
            ingress_body_cap: None,
            egress_resolving: None,
            adopted_apps: adopted_placements::AdoptedApps::new(),
        }
    }

    /// A shared drain handle for the Wrapper proxy, so it counts in-flight
    /// requests to backends this agent is retiring (DEP5). The completion
    /// channel's receiver is dropped: the retire path waits via
    /// `wait_drained`, not the notification stream.
    pub fn drains_handle(&self) -> crate::wrapper::draining::SharedDrains {
        self.drains.clone()
    }

    /// The lease Wrapper checks before routing a cluster request.
    pub fn view_lease_handle(&self) -> std::sync::Arc<crate::onion::lease::ViewLease> {
        self.view_lease.clone()
    }

    /// Get a shared handle to the deploy history for the API.
    pub fn deploy_history_handle(&self) -> Arc<tokio::sync::RwLock<DeployHistory>> {
        Arc::clone(&self.deploy_history)
    }

    /// Set the sink that container log lines are forwarded to.
    ///
    /// The binary drains this into the LogStore so container output is
    /// queryable. Without it, container output is only reachable live via
    /// `relish logs` (which asks the runtime directly).
    ///
    /// `resume` is the store's checkpoint as it opened: each forwarder
    /// starts its capture files there, so a restarted agent reads only the
    /// output the store doesn't hold yet.
    pub fn set_log_sink(
        &mut self,
        log_tx: mpsc::Sender<crate::ketchup::types::LogRecord>,
        resume: crate::ketchup::types::CaptureOffsets,
    ) {
        self.log_tx = Some(log_tx);
        self.capture_offsets = Arc::new(resume);
    }

    /// Attach process-wide readiness and capability evidence.
    pub fn set_readiness_tracker(&mut self, readiness: crate::bun::readiness::ReadinessTracker) {
        self.readiness = Some(readiness);
    }

    /// Attach the cluster event store used by the TUI and events API.
    pub fn set_event_store(
        &mut self,
        events: Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>,
    ) {
        self.events = Some(events);
    }

    /// Get a shared handle to the ingress routing table.
    ///
    /// The Wrapper proxy reads routes from this table; the agent
    /// rebuilds it on every deploy, stop, and health change.
    pub fn routing_table_handle(
        &self,
    ) -> Arc<tokio::sync::RwLock<crate::wrapper::routing::RoutingTable>> {
        Arc::clone(&self.routing_table)
    }

    /// Subscribe to service-map snapshots.
    ///
    /// The agent publishes a snapshot whenever the map changes (same
    /// cadence as routing-table rebuilds). The DNS responder resolves
    /// `.internal` names from these snapshots.
    pub fn service_map_watch(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::onion::service_map::ServiceMap> {
        self.service_map_tx.subscribe()
    }

    /// Subscribe to the set of services under an active `DnsNxdomain` fault.
    ///
    /// The DNS responder reads this alongside the service map: a service in
    /// the set is answered with NXDOMAIN even if it resolves. The agent
    /// republishes on every fault apply/clear/expire.
    pub fn dns_faults_watch(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::onion::dns::DnsFaultState> {
        self.dns_faults_tx.subscribe()
    }

    /// Set the image trust policy (from node config). When it requires
    /// signatures, deploys verify Pickle-hosted images before creating them.
    pub fn set_trust_policy(&mut self, trust_policy: crate::config::node::TrustPolicySection) {
        self.trust_policy = trust_policy;
    }

    /// Set where this node reads cosign signatures from (F03 U3).
    pub fn set_signature_source(&mut self, source: crate::pickle::cosign::SignatureSource) {
        self.signature_source = Some(source);
    }

    /// Shared admission ledger for applications and delegated task attempts.
    pub fn execution_budget(&self) -> Arc<super::execution_budget::ExecutionBudget> {
        self.supervisor.execution_budget()
    }

    /// Set the node's schedulable capacity (system totals minus the
    /// `[resources]` reservation). Reported in every StateReport.
    pub fn set_node_capacity(&mut self, cpu_millicores: u32, memory_mb: u32) {
        self.supervisor
            .execution_budget()
            .set_capacity(crate::meat::Resources::new(
                u64::from(cpu_millicores),
                u64::from(memory_mb) * 1024 * 1024,
                u32::MAX,
            ));
        self.capacity_cpu_millicores = cpu_millicores;
        self.capacity_memory_mb = memory_mb;
    }

    /// Thread the parsed `[process_workloads]` policy into the supervisor
    /// (D17/H8). Without this the supervisor keeps its deny-by-default
    /// constructor policy, so an operator's allowlist would be ignored.
    pub fn set_process_config(
        &mut self,
        config: crate::config::process_workloads::ProcessWorkloadsConfig,
    ) {
        self.supervisor.set_process_config(config);
    }

    /// Thread the host-path policy built from `node.toml` into the supervisor.
    /// Without this every volume or config-file `source` is refused.
    pub fn set_host_path_policy(&mut self, policy: super::host_paths::HostPathPolicy) {
        self.supervisor.set_host_path_policy(policy);
    }

    /// Thread the `[runtime]` knob allowlist from `node.toml` into the
    /// supervisor (#1122). Without this every runtime knob is refused.
    pub fn set_runtime_allowlist(&mut self, allowlist: crate::grill::knobs::RuntimeAllowlist) {
        self.supervisor.set_runtime_allowlist(allowlist);
    }

    /// Thread the parsed `[smoker]` duration limits in, so faults are bounded
    /// by config rather than only the hardcoded 24h backstop.
    pub fn set_smoker_config(&mut self, config: crate::smoker::config::SmokerConfig) {
        self.smoker_config = config;
    }

    /// Set the node leaf lifetime this member signs joining nodes with.
    pub fn set_node_leaf_lifetime(&mut self, lifetime: std::time::Duration) {
        self.node_leaf_lifetime = lifetime;
    }

    /// Thread the `[secret_providers.*]` tables in. Without this the node
    /// runs no provider, and every `PROVIDER[...]` launch fails closed.
    pub fn set_secret_providers(
        &mut self,
        providers: crate::sesame::secret_provider::SecretProviders,
    ) {
        self.secret_providers = providers;
    }

    /// Thread `[runtime] stop_confirmation_timeout_secs` in: how long each
    /// step of a stop or force-kill may wait for the runtime to confirm it.
    pub fn set_stop_confirmation_timeout(&mut self, timeout: std::time::Duration) {
        self.stop_confirmation_timeout = timeout;
    }

    /// Configure the opt-in node-pressure helper and clean owned crash
    /// leftovers. The result feeds capability evidence.
    pub fn configure_node_pressure(
        &mut self,
        limits: crate::smoker::node_pressure::NodePressureLimits,
        executable: std::path::PathBuf,
    ) -> bool {
        // Configuration happens before the loop starts, so no task holds it.
        self.node_pressure
            .try_lock()
            .is_ok_and(|mut controller| controller.configure(limits, executable))
    }

    /// Record detected platform capabilities (GPUs, rootless mode) so the
    /// supervisor refuses workloads this node can't honour (D15/M22).
    pub fn set_platform_capabilities(
        &mut self,
        capabilities: crate::bun::supervisor::PlatformCapabilities,
    ) {
        self.supervisor.set_capabilities(capabilities);
    }

    /// Set the base directory for managed volumes (`[storage] volumes`).
    /// The constructors default it; the binary overrides from config.
    pub fn set_volumes_dir(&mut self, dir: std::path::PathBuf) {
        self.volume_snapshots = crate::grill::btrfs::takes_consistent_cuts(&dir);
        self.volumes_dir = dir;
    }

    /// Stand a directory in for the cgroup v2 mount.
    #[cfg(test)]
    pub(crate) fn set_cgroup_mount(&mut self, mount: std::path::PathBuf) {
        self.cgroup_mount = mount;
    }

    /// Configure the actual protected listener ports, explicit enrolment peers
    /// and operator networks allowed to the management port. This grants
    /// network reachability only; protocol authentication still applies.
    pub fn configure_perimeter(
        &mut self,
        cluster_ports: Vec<u16>,
        management_port: u16,
        bootstrap_peers: Vec<String>,
        operator_cidrs: Vec<String>,
    ) {
        self.perimeter_config.cluster_ports = cluster_ports;
        self.perimeter_config.management_port = management_port;
        self.perimeter_config.bootstrap_peers = bootstrap_peers;
        self.perimeter_config.operator_cidrs = operator_cidrs;
        self.last_firewall_inputs = None;
    }

    /// Follow the cluster's failover addresses (#2109): the perimeter lets
    /// each answer on `ingress_ports` and nothing else.
    /// Give the agent the holder loop's handle, so an upgrade whose exec
    /// fails can tell the loop the node isn't going after all (#2109).
    pub fn set_address_handover(&mut self, handover: crate::bun::addresses::HandoverHandle) {
        self.address_handover = Some(handover);
    }

    pub fn follow_failover_addresses(
        &mut self,
        addresses: tokio::sync::watch::Receiver<std::collections::BTreeSet<std::net::IpAddr>>,
        ingress_ports: Vec<u16>,
    ) {
        self.failover_addresses = Some(addresses);
        self.perimeter_config.ingress_ports = ingress_ports;
        self.last_firewall_inputs = None;
    }

    /// Enable or disable the perimeter firewall. In-process multi-node tests
    /// run several agents on one host and must not spawn `nft` against the
    /// shared host firewall (`with_cluster` enables it by default on Linux).
    pub fn set_perimeter_enabled(&mut self, enabled: bool) {
        self.perimeter_config.enabled = enabled;
        self.published_ports.set_enabled(enabled);
    }

    /// Set this node's `[ingress] max_request_body_bytes`. A route asking for
    /// a larger `max_request_body` is then reported with a warning event
    /// when the routing table is rebuilt; the proxy serves it with the cap.
    pub fn set_ingress_body_cap(&mut self, cap: u64) {
        self.ingress_body_cap = Some(cap);
    }

    /// Construct after startup retirement, sharing the agent's exact runtime.
    pub fn delegated_task_runner(
        &self,
        data: &std::path::Path,
    ) -> std::io::Result<super::task_runtime::OwnedRunner<G>> {
        let mut runner =
            super::task_runtime::OwnedRunner::for_data_dir(self.supervisor.grill().clone(), data)?
                .with_log_sink(self.log_tx.clone(), self.capture_offsets.clone())
                .with_live_attempts(self.live_attempts.clone());
        if let Some(cluster) = &self.cluster
            && let (Some(council), Some(ikm)) = (&cluster.council, cluster.wrapping_ikm)
        {
            runner = runner.with_secrets(council.clone(), ikm);
        }
        Ok(runner)
    }
    /// The job and task-array attempts running on this node, as the task
    /// runtime lists them.
    pub fn live_attempts(&self) -> Arc<crate::bun::live_attempts::LiveAttempts> {
        self.live_attempts.clone()
    }

    /// The network state delegated job runtimes share with this agent.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub fn delegated_network(
        &self,
    ) -> std::sync::Arc<crate::bun::task_namespace::DelegatedNetwork> {
        self.delegated_network.clone()
    }

    /// The resolver every egress allowlist implicitly permits.
    pub fn workload_dns(&self) -> Option<std::net::Ipv4Addr> {
        self.workload_dns
    }

    /// The same kernel owner used by apps, for delegated source ancestry.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub fn delegated_namespace_kernel(
        &self,
    ) -> Option<std::sync::Arc<tokio::sync::Mutex<crate::onion::ebpf::loader::OnionEbpf>>> {
        self.supervisor
            .grill()
            .honours_cgroup_path()
            .then(|| self.onion_ebpf.clone())
            .flatten()
    }

    /// Attach a loaded eBPF handle so the agent can write fault and
    /// egress map entries (L8). Only present with the `ebpf` feature;
    /// `bun` calls this at startup when `[ebpf] enabled`.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub async fn set_onion_ebpf(
        &mut self,
        ebpf: std::sync::Arc<tokio::sync::Mutex<crate::onion::ebpf::loader::OnionEbpf>>,
    ) {
        let capability = {
            let handle = ebpf.lock().await;
            crate::sesame::egress::EgressEnforcementCapability {
                connect_ipv4: handle.is_attached(),
                connect_ipv6: handle.connect6_attached(),
                udp_ipv4: handle.sendmsg4_attached(),
                udp_ipv6: handle.sendmsg6_attached(),
                pre_start: self.supervisor.grill().honours_cgroup_path(),
            }
        };
        self.supervisor.set_egress_capability(capability);
        self.onion_ebpf = Some(ebpf);
    }

    /// Configure the kernel-truth sweep interval (`[ebpf]
    /// sweep_interval_secs`); 0 disables the sweep.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub fn set_ebpf_sweep_interval(&mut self, secs: u64) {
        self.ebpf_sweep_interval_secs = secs;
    }

    /// No-op without the eBPF data path.
    #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
    pub fn set_ebpf_sweep_interval(&mut self, _secs: u64) {}

    /// Record the DNS nameserver workloads use, so every egress allowlist
    /// can resolve names through it. Call before recovery reprograms any
    /// allowlist.
    pub fn set_workload_dns(&mut self, nameserver: std::net::Ipv4Addr) {
        self.workload_dns = Some(nameserver);
    }

    /// Enable on-disk instance records under `dir` ({data_dir}/instances).
    /// Call before deploying anything; also enables `adopt_recorded_instances`.
    pub fn set_records_dir(&mut self, dir: PathBuf) {
        self.records_dir = Some(dir);
    }

    /// Override how long an ordinary stop waits after SIGTERM before it
    /// escalates to SIGKILL. Production keeps `STOP_GRACE_SECS`; tests
    /// whose runtime ignores SIGTERM on purpose use a short grace instead
    /// of waiting the full ten seconds.
    pub fn set_stop_grace(&mut self, grace: std::time::Duration) {
        self.stop_grace = grace;
    }

    /// Override how long a deploy waits on each init container and on the
    /// runtime to answer about one. Production keeps [`InitWait::default`];
    /// tests whose runtime never answers on purpose use a short patience.
    pub fn set_init_wait(&mut self, wait: InitWait) {
        self.init_wait = wait;
    }

    /// Override how long node shutdown may spend stopping instances
    /// gracefully before it kills what still runs. Production keeps
    /// `SHUTDOWN_STOP_BUDGET`, as with `set_stop_grace`.
    pub fn set_shutdown_budget(&mut self, budget: std::time::Duration) {
        self.shutdown_budget = budget;
    }

    /// The loop's turn meter, for the metrics collector to export.
    pub fn loop_meter(&self) -> Arc<super::loop_meter::LoopTurnMeter> {
        Arc::clone(&self.loop_meter)
    }

    /// Attach the self-upgrade manager (enables the upgrade commands).
    pub fn set_upgrade_manager(&mut self, manager: crate::upgrade::manager::UpgradeManager) {
        self.upgrade = Some(manager);
    }

    /// Spawn a background forwarder that streams a started instance's log lines
    /// into the configured log sink. No-op if no sink is set.
    ///
    /// Runs off the event loop (the grill handle is cloned into the task), so
    /// following logs never blocks the agent.
    fn spawn_log_forwarder(&self, instance_id: &InstanceId, app_name: &str, namespace: &str) {
        #[cfg(test)]
        let _ = self.loop_stalls.reach(LoopStall::LogForwarder);
        let Some(log_tx) = self.log_tx.clone() else {
            return;
        };
        let grill = self.supervisor.grill().clone();
        let id = instance_id.clone();
        let app = app_name.to_string();
        let namespace = namespace.to_string();

        let (line_tx, mut line_rx) = mpsc::channel::<crate::ketchup::types::CapturedLine>(256);
        // Producer: the runtime streams complete lines into line_tx, starting
        // each capture file where the store's checkpoint stopped (#308). An
        // adopted instance's earlier output is neither re-read nor, should a
        // line come round again, ingested twice: the store drops it.
        let follow_grill = grill;
        let follow_id = id.clone();
        let resume = Arc::clone(&self.capture_offsets);
        tokio::spawn(async move {
            follow_grill.follow_logs(&follow_id, line_tx, &resume).await;
        });
        // Consumer: tag each line and forward it to the log sink.
        tokio::spawn(async move {
            while let Some(captured) = line_rx.recv().await {
                let record = crate::ketchup::types::LogRecord {
                    app: app.clone(),
                    namespace: namespace.clone(),
                    instance: id.0.clone(),
                    stream: captured.stream,
                    line: captured.line,
                    position: captured.position,
                };
                if log_tx.send(record).await.is_err() {
                    break;
                }
            }
        });
    }

    /// Run the agent event loop until shutdown is requested.
    pub async fn run(&mut self) {
        self.run_loop(None).await;
    }

    /// Run the agent, acknowledging readiness after initial capability collection.
    pub async fn run_with_readiness(&mut self, ready: super::readiness::ReadySignal) {
        self.run_loop(Some(ready)).await;
    }

    async fn run_loop(&mut self, ready: Option<super::readiness::ReadySignal>) {
        let mut health_interval = tokio::time::interval(HEALTH_TICK_INTERVAL);
        let mut last_health_tick = tokio::time::Instant::now();

        if let Some(readiness) = self.readiness.clone() {
            let (capabilities, _) = self.live_egress_report_state().await;
            // LOOP-INLINE: in-memory lock, no I/O
            readiness.set_capabilities(capabilities).await;
        }

        self.publish_status();
        if let Some(ready) = ready {
            ready.ready();
        }

        loop {
            // Commands come before a tick that is merely due (#260), but a
            // steady stream of them must not hold the tick off for good:
            // health probes, restarts and retirements all run from it.
            let turn = if last_health_tick.elapsed() >= HEALTH_TICK_STARVATION_BOUND {
                let turn = self.begin_turn(LoopBranch::HealthTick, None);
                self.run_health_tick().await;
                last_health_tick = tokio::time::Instant::now();
                health_interval.reset();
                turn
            } else {
                // Branches are polled in order, so the periodic tick runs only
                // when nothing else is waiting. A tick can take seconds (every
                // pending restart retries its runtime cleanup), and ticks that
                // fall behind are due at once. Polled in random order, each
                // queued command had to win a coin toss against the next slow
                // tick; callers timed out, the consumer view that would let
                // restarts finish never landed, and the node stopped
                // answering. Now a command waits for at most the tick already
                // running.
                //
                // Only branches that can't flood sit above commands. The
                // report worker asks for a snapshot once per interval, and
                // at most twice a second for early reports (#3374). Stop
                // completions come from stops already started, one each, and
                // identity signings from provisions already started, at most
                // one per instance. Restart steps are one per restart in
                // flight (`RESTARTS_IN_FLIGHT_LIMIT` at most), and the tick
                // runs one state sweep at a time. Every deploy op comes from a deploy task
                // that waits for its reply before sending the next, so no more
                // of them wait than there are deploys and probes in flight. Commands come from
                // any number of callers taking turns; during a `relish test`
                // pulse the channel is never empty, and below it a deploy's
                // first step waited out its 300 s deadline.
                tokio::select! {
                    biased;
                    _ = self.shutdown.cancelled() => {
                        self.abandon_pending_stops();
                        self.abandon_identity_signings();
                        // An upgrade still preparing leaves its caller a
                        // closed channel, and the node on its current binary.
                        self.follow_ups.abort_all();
                        self.off_loop_work.abandon_all();
                        self.network_reference_reads.abandon_all();
                        self.shutdown_all().await;
                        break;
                    }
                    Some(req) = Self::recv_snapshot(&mut self.cluster) => {
                        let turn = self.begin_turn(LoopBranch::Snapshot, None);
                        self.handle_snapshot_request(req).await;
                        turn
                    }
                    Some(outcome) = self.stop_waits.join_next_with_id(),
                        if !self.stop_waits.is_empty() => {
                        let turn = self.begin_turn(LoopBranch::StopWait, None);
                        self.complete_app_stop(outcome).await;
                        turn
                    }
                    Some(outcome) = self.identity_signing_tasks.join_next_with_id(),
                        if !self.identity_signing_tasks.is_empty() => {
                        let turn = self.begin_turn(LoopBranch::IdentitySigning, None);
                        self.finish_identity_provision(outcome).await;
                        turn
                    }
                    Some(outcome) = self.restart_steps.join_next_with_id(),
                        if !self.restart_steps.is_empty() => {
                        let turn = self.begin_turn(LoopBranch::RestartStep, None);
                        self.finish_restart_step(outcome).await;
                        turn
                    }
                    Some(sweep) = self.state_sweeps.join_next(),
                        if !self.state_sweeps.is_empty() => {
                        let turn = self.begin_turn(LoopBranch::StateSweep, None);
                        self.apply_state_sweep(sweep).await;
                        turn
                    }
                    Some(done) = self.follow_ups.join_next_with_id(),
                        if !self.follow_ups.is_empty() => {
                        let turn = self.begin_turn(LoopBranch::FollowUp, None);
                        self.apply_follow_up(done).await;
                        turn
                    }
                    // A consumer synchronisation journals one write a turn
                    // (#505). Its steps take turns with everything below:
                    // this branch yields once after each step, and the one
                    // under commands takes the step when nothing else waits.
                    // No step runs while a step's or a probe's write is in
                    // flight.
                    _ = std::future::ready(()), if self.consumer_syncs.step_first()
                        && !self.discovery_write_in_flight() => {
                        let turn = self.begin_consumer_sync_turn();
                        self.continue_consumer_sync().await;
                        turn
                    }
                    // A write that outlasted its turn has landed (#890,
                    // #1255, #1266, #1263): take the step's remainder, or
                    // install the probe's publication, now. Every other
                    // writer's next ask collects its own.
                    outcome = Self::discovery_write_done(&mut self.discovery_ownership),
                        if self.discovery_write_in_flight() => {
                        let turn = self.begin_landing_turn();
                        self.land_write_in_flight(outcome).await;
                        turn
                    }
                    // Receipt acknowledgements that arrived while a write
                    // was in flight (#1340) take the journal once it is
                    // free. They come only from commands, below, and one
                    // turn takes all of them, so this branch can't flood.
                    _ = std::future::ready(()), if self.receipt_confirmations.is_waiting()
                        && !self.discovery_write_in_flight() => {
                        let turn = self.begin_receipt_turn();
                        self.confirm_waiting_receipts().await;
                        turn
                    }
                    Some(op) = self.deploy_ops_rx.recv() => {
                        let turn = self.begin_turn(LoopBranch::DeployOp, Some(op.name()));
                        self.handle_deploy_op(op).await;
                        turn
                    }
                    Some(cmd) = self.command_rx.recv() => {
                        let turn = self.begin_turn(LoopBranch::Command, Some(cmd.name()));
                        self.handle_command(cmd).await;
                        turn
                    }
                    _ = std::future::ready(()), if !self.consumer_syncs.is_idle()
                        && !self.discovery_write_in_flight() => {
                        let turn = self.begin_consumer_sync_turn();
                        self.continue_consumer_sync().await;
                        turn
                    }
                    _ = health_interval.tick() => {
                        let turn = self.begin_turn(LoopBranch::HealthTick, None);
                        self.run_health_tick().await;
                        last_health_tick = tokio::time::Instant::now();
                        turn
                    }
                }
            };
            // Local changes only mark the consumer view stale, so a burst of
            // them costs one republication, and the old view serves meanwhile.
            // The republication is queued here, and its inventory read and
            // writes go on in turns of their own (#603); a turn that took a
            // step leaves it for the next, so no turn takes two of them.
            if !self.consumer_syncs.end_turn() {
                self.start_consumer_refresh().await;
            }
            // A state read or stop this turn may have killed a host
            // workload whose owner had died (#3102).
            self.record_orphan_stops().await;
            // Status readers answer from this, not by queueing for a turn.
            self.publish_status();
            self.wake_for_report_news();
            self.turn_deadline = None;
            self.loop_meter.finish(turn);
        }
    }

    /// Start timing a turn, and start the clock on what it may spend
    /// waiting for work it can retry ([`TURN_RUNTIME_BUDGET`]).
    fn begin_turn(
        &mut self,
        branch: LoopBranch,
        detail: Option<&'static str>,
    ) -> super::loop_meter::Turn {
        self.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
        #[cfg(test)]
        self.loop_stalls.begin_turn();
        self.loop_meter.begin(branch, detail)
    }

    /// Start a turn that takes the next consumer-sync step, named after
    /// that step, so a slow one's log line says which it was (#890).
    fn begin_consumer_sync_turn(&mut self) -> super::loop_meter::Turn {
        let step = self.consumer_syncs.next_step_label();
        self.begin_turn(LoopBranch::FollowUp, Some(step))
    }

    /// Start the turn that takes a write in flight once it has landed,
    /// named after whoever waited for the write.
    fn begin_landing_turn(&mut self) -> super::loop_meter::Turn {
        if let Some((branch, landed)) = self.write_in_flight_landing_turn() {
            return self.begin_turn(branch, Some(landed));
        }
        self.begin_consumer_sync_turn()
    }

    /// When the turn in progress must give up on a runtime read or other
    /// work it can retry later. Outside a turn (startup adoption, or a test
    /// driving a handler directly) nothing else is waiting, so each wait gets
    /// [`OUTSIDE_TURN_RUNTIME_PATIENCE`] instead.
    fn turn_deadline(&self) -> tokio::time::Instant {
        self.turn_deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + OUTSIDE_TURN_RUNTIME_PATIENCE)
    }

    /// What a deploy worker or a restart step resolves egress allowlists
    /// with, off the loop.
    fn egress_resolver(&self) -> launch_evidence::EgressResolver {
        launch_evidence::EgressResolver {
            #[cfg(test)]
            stalls: Arc::clone(&self.loop_stalls),
        }
    }

    /// The loop's periodic work: health probes, restarts, retirements,
    /// fault expiry, firewall reconciliation and identity rotation.
    async fn run_health_tick(&mut self) {
        self.reopen_uncertain_discovery().await;
        self.collect_landed_egress_write().await;
        if let Err(error) = self.fence_lapsed_view().await {
            crate::diag!("bun: withdrawing the lapsed cluster view awaits retry: {error}");
        }
        self.drive_startup_retirements().await;
        self.drive_deferred_retirements().await;
        self.refresh_egress_readiness().await;
        self.run_health_checks().await;
        self.begin_state_sweep();
        self.relaunch_due_sidecars();
        self.probe_due_sidecars();
        self.drive_pending_restarts().await;
        self.expire_faults().await;
        self.reconcile_firewall().await;
        if self.namespace_firewall_stale || self.delegated_network_changed() {
            self.sync_firewall_ebpf().await;
        }
        self.reresolve_egress();
        self.sweep_kernel_networking().await;
        let trust_bundle = self.workload_trust_bundle().await;
        self.check_identity_rotation(trust_bundle.as_deref());
    }

    /// Receive a snapshot request from the cluster handle, or pend forever.
    async fn recv_snapshot(cluster: &mut Option<ClusterHandle>) -> Option<CollectSnapshotRequest> {
        match cluster {
            Some(handle) => handle.snapshot_rx.recv().await,
            None => std::future::pending().await,
        }
    }
}

/// Return the last `n` lines of a string.
///
/// If the string has fewer than `n` lines, the whole string is returned.
/// Preserves a trailing newline if present.
pub fn tail_lines(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    let result = lines[start..].join("\n");
    if s.ends_with('\n') && !result.is_empty() {
        format!("{result}\n")
    } else {
        result
    }
}

#[cfg(test)]
mod tests;
