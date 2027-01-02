//! Cluster orchestration: the leader scheduling loop and the per-node
//! placement reconciler (Stage 4 W6, L1).
//!
//! The design is desired-state-driven, not push-RPC: `relish apply`
//! commits `AppSpec`s to Raft; the leader schedules them into
//! `SchedulingDecision`s (also in Raft); every node polls the leader
//! for "what is assigned to me" and reconciles its local instances to
//! match. Reconciliation is idempotent, so crashes, retries, and
//! leadership changes self-heal — there is no per-instance RPC whose
//! failure needs bespoke bookkeeping.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::bun::agent::{AgentCommand, ApplyEvent};
use crate::cluster::applied::{AppliedMap, AssignmentState};
use crate::cluster::home_problem::{self, HomeProblem, HomeProblemCode, HomeProblems};
use crate::config::app::AppSpec;
use crate::config::{Config, Replicas};
use crate::council::node::CouncilNode;
use crate::council::types::{CouncilNodeInfo, CouncilResponse, RaftRequest};
use crate::meat::LabelMatch;
use crate::meat::cluster_state::{ClusterStateCache, SchedulerNodeState};
use crate::meat::types::{NodeId, Resources};
use crate::mustard::membership::MembershipSnapshot;
use crate::mustard::state::NodeState;
use crate::reporting::aggregator::AggregatedState;

/// How often the leader re-evaluates scheduling and nodes poll their
/// assignments.
pub(crate) const RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
const RECONCILE_IO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one scheduler or autoscaler write may wait to commit before
/// the loop moves on. The loop replans from committed state next tick, so a
/// write that later commits is picked up then, and one that never does
/// can't hold up every other app's placement.
const SCHEDULER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How many times one tick plans a placement pass. A pass refused because
/// another writer moved the log is planned again from fresh state (#2369);
/// a writer that never pauses leaves the rest to the next tick.
const MAX_PASS_PLANS: usize = 3;
/// How many retirements one reconcile cycle has in flight at once.
const MAX_CONCURRENT_RETIREMENTS: usize = 4;

/// The deadline for one retirement: queueing behind other agent commands,
/// then the longest a confirmed stop can take.
fn retire_timeout(io_timeout: Duration, stop_confirmation_timeout: Duration) -> Duration {
    io_timeout + crate::bun::agent::stop_completion_bound(stop_confirmation_timeout)
}

/// The deadline for retiring the app `state` records (#1309): `base`, plus
/// what the app's own stop hooks and sidecars add to a stop
/// ([`crate::bun::agent::app_stop_allowance`]). Only an applied assignment
/// records the spec it ran; a pending one keeps `base`.
fn retirement_deadline(
    base: Duration,
    state: Option<&AssignmentState>,
    stop_confirmation_timeout: Duration,
) -> Duration {
    let Some(AssignmentState::Applied { fingerprint }) = state else {
        return base;
    };
    serde_json::from_str::<AppSpec>(fingerprint).map_or(base, |spec| {
        base.saturating_add(crate::bun::agent::app_stop_allowance(
            &spec,
            stop_confirmation_timeout,
        ))
    })
}

/// The longest one owner may take, once a test lease is released, to confirm
/// its share of the cleanup: waiting for its next placement poll, one whole
/// retirement, then its acknowledgement to the leader. Owners retire side by
/// side, so this also bounds the whole release. A retirement never waits for
/// a deploy: a reconcile cycle retires before it deploys, and keeps polling
/// and retiring while it waits on a deploy. It can still queue behind the
/// same owner's previous retirement batch, if that batch is still running.
pub fn lease_retirement_bound(stop_confirmation_timeout: Duration) -> Duration {
    RECONCILE_INTERVAL
        + retire_timeout(RECONCILE_IO_TIMEOUT, stop_confirmation_timeout)
        + RECONCILE_IO_TIMEOUT
}

/// The leader's latest reading of the endpoint withdrawal ledger, exported as
/// Mayo metrics by Bun's collection loop. Followers report zero: only the
/// leader judges the replicated ledger.
#[derive(Debug, Default)]
pub struct WithdrawalLedgerGauge {
    occupancy_permille: std::sync::atomic::AtomicU64,
    pending_generations: std::sync::atomic::AtomicU64,
}

impl WithdrawalLedgerGauge {
    const fn new() -> Self {
        Self {
            occupancy_permille: std::sync::atomic::AtomicU64::new(0),
            pending_generations: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Record the leader's view of the ledger.
    pub fn record(&self, withdrawals: &crate::onion::withdrawal::EndpointWithdrawals) {
        use std::sync::atomic::Ordering::Relaxed;
        let permille = (withdrawals.occupancy() * 1000.0).round() as u64;
        self.occupancy_permille.store(permille, Relaxed);
        self.pending_generations
            .store(withdrawals.pending.len() as u64, Relaxed);
    }

    /// Forget the reading once this node stops leading.
    pub fn clear(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.occupancy_permille.store(0, Relaxed);
        self.pending_generations.store(0, Relaxed);
    }

    /// Samples for Mayo: occupancy as a 0–1 ratio of the tightest bound, and
    /// the number of retained generations.
    pub fn samples(&self) -> [(&'static str, f64); 2] {
        use std::sync::atomic::Ordering::Relaxed;
        [
            (
                "discovery_withdrawal_ledger_occupancy_ratio",
                self.occupancy_permille.load(Relaxed) as f64 / 1000.0,
            ),
            (
                "discovery_withdrawal_pending_generations",
                self.pending_generations.load(Relaxed) as f64,
            ),
        ]
    }
}

static WITHDRAWAL_LEDGER: WithdrawalLedgerGauge = WithdrawalLedgerGauge::new();

/// The process-wide gauge the leader loop updates.
pub fn withdrawal_ledger_gauge() -> &'static WithdrawalLedgerGauge {
    &WITHDRAWAL_LEDGER
}

/// Ledger occupancy at which the leader starts warning. Publication itself
/// only stops at 100%, so this leaves room to decommission a lost node.
const WITHDRAWAL_BACKLOG_WARNING: f64 = 0.75;

/// Readiness subsystem the leader degrades while the withdrawal ledger is
/// close to refusing catalogue updates. It is informational: scheduling
/// continues, but operators see which nodes owe receipts.
pub const WITHDRAWAL_BACKLOG_SUBSYSTEM: &str = "discovery:withdrawal-backlog";

/// Operator warning once the withdrawal ledger nears its bound, naming the
/// consumers that owe receipts and whether gossip still sees them alive.
pub(crate) fn withdrawal_backlog_warning(
    withdrawals: &crate::onion::withdrawal::EndpointWithdrawals,
    alive: &HashSet<&str>,
) -> Option<String> {
    let occupancy = withdrawals.occupancy();
    if occupancy < WITHDRAWAL_BACKLOG_WARNING {
        return None;
    }
    let mut owing: Vec<_> = withdrawals.owed_by_consumer().into_iter().collect();
    // Most-owing first; a lost node usually owes every retained generation.
    owing.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let owing = owing
        .iter()
        .map(|(node, generations)| {
            let state = if alive.contains(node) {
                "alive"
            } else {
                "not alive"
            };
            format!("{node} ({generations} generations, {state})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "endpoint withdrawal ledger is {:.0}% full; catalogue updates stop at 100%. \
         Receipts owed by: {owing}. If a node is permanently gone, run \
         `relish decommission-node <node> --workloads-stopped --reason <why>` (an app with a \
         [standby] starts empty then: see what `relish wtf` says first)",
        occupancy * 100.0
    ))
}

/// The leader's clock in milliseconds since the Unix epoch, for the times
/// its rollout advances record. A clock before 1970 reads as 0.
fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// One app assigned to a node, as served by `/v1/placements/{node}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeAssignment {
    pub name: String,
    pub namespace: String,
    /// The cluster-wide ordinals of the replicas assigned to the node,
    /// lowest first. Their count is the node's share of the app.
    pub ordinals: Vec<u32>,
    pub spec: AppSpec,
    /// The app's rollout hasn't reached this node yet (#692), and `spec` is
    /// the last version that rolled out everywhere. The node keeps running
    /// whatever version it runs: it starts `spec` only for a first
    /// placement, and follows a scale change only of the version it runs.
    #[serde(default)]
    pub held: bool,
    /// A council recovery holds the app on this node (#3309): start it only
    /// on managed volumes the node already has, never on new, empty ones.
    pub existing_volumes_only: bool,
}

/// An ingress route distributed to every node, including nodes without replicas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressAssignment {
    /// Application name.
    pub name: String,
    /// Application namespace.
    pub namespace: String,
    /// Desired ingress configuration.
    pub config: crate::config::app::IngressSpec,
}

/// Every ingress route the cluster serves, for every node's routing table.
///
/// A stopped app keeps its spec, so the next apply restores it, but serves no
/// traffic. It has no route, and the proxy answers 404 for its host.
pub fn cluster_ingress(desired: &crate::council::types::DesiredState) -> Vec<IngressAssignment> {
    desired
        .apps
        .iter()
        .filter(|(id, _)| !desired.stopped_apps.contains(*id))
        .filter_map(|(id, spec)| {
            spec.ingress.clone().map(|config| IngressAssignment {
                name: id.name.clone(),
                namespace: id.namespace.clone(),
                config,
            })
        })
        .collect()
}

/// An exact lease generation whose runtime ownership must retire on one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRetirement {
    /// Immutable lease identifier; namespace reuse cannot acknowledge another lease.
    pub lease_id: String,
    /// Application and node whose absence the reconciler must establish.
    pub placement: crate::testkit::lease::LeasedPlacement,
}

/// The full assignment list for a node.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeAssignments {
    pub apps: Vec<NodeAssignment>,
    /// Confirmed-cleanup instructions, including nodes absent from current placement.
    pub retirements: Vec<LeaseRetirement>,
    /// Committed publication generation shared by this catalogue and its instructions.
    pub endpoint_generation: u64,
    /// Current cluster-wide catalogue, required even when explicitly empty.
    pub endpoint_catalog: crate::onion::catalog::EndpointCatalog,
    /// This consumer's original routes awaiting confirmed local withdrawal.
    pub endpoint_withdrawals: Vec<crate::onion::withdrawal::EndpointWithdrawalInstruction>,
    /// Cluster-wide ingress routes, independent of local placements.
    #[serde(default)]
    pub ingress: Vec<IngressAssignment>,
    /// The ownership epoch of each replica placed here that a move has
    /// touched (#657). A replica missing from it is at epoch 0. The node
    /// runs a replica only at an epoch above its move fence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub epochs: Vec<crate::moves::node::ReplicaGrant>,
    /// The moves this node takes part in, as source or target (#657).
    #[serde(
        default,
        skip_serializing_if = "crate::moves::node::NodeMoves::is_empty"
    )]
    pub moves: crate::moves::node::NodeMoves,
    /// Which council the epochs belong to ([`crate::moves::council_generation`]).
    /// Empty from a leader that doesn't say; the node's fence then keeps the
    /// council it has.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub move_generation: String,
    /// The standbys this node takes part in, as home or standby (#2114).
    pub standbys: Vec<crate::standby::node::StandbyOrder>,
    /// Which received copies must stay wherever they are, and the
    /// standbys this node is the home of, lost ones included (#2114).
    pub standby_standing: crate::standby::node::StandbyStanding,
}

/// How the leader's scheduling loop is configured.
#[derive(Debug, Clone)]
pub struct LeaderSchedulerSettings {
    /// Every placement needs live internal DNS (`[dns] enabled`).
    pub dns_required: bool,
    /// The learning period a new leader waits out before it schedules.
    pub reconstruction: crate::config::node::ReconstructionSection,
    /// How long an alive node whose reports went stale keeps its placements
    /// before they move (`[reporting_tree] stale_node_grace_secs`, D28).
    pub stale_node_grace: Duration,
    /// How often nodes report on their timers (`[reporting_tree]
    /// report_interval_secs`): the spacing two reports need before they
    /// count as evidence about a carried rollout step (#3374).
    pub report_interval: Duration,
    /// The members and job chunks the loop judges a drain by (#659). `bun`
    /// passes a handle it fills once its API exists; a default one is never
    /// filled.
    pub drain_view: DrainView,
    /// How a cold move this leader requests for a drain could carry its
    /// volumes (#657): node certificates, the development opt-in, or
    /// neither, which the council refuses for a volume app.
    pub volume_transport: crate::moves::VolumeTransport,
}

/// Spawn the leader's scheduling loop, with state reconstruction (L4).
///
/// Leader-only (checked every tick, so leadership changes need no
/// start/stop dance). A freshly-elected leader first runs a *learning
/// period*: it waits for enough workers to report their actual running
/// apps before it schedules anything. Without this, a new leader would
/// re-place apps that are already running but haven't reported yet,
/// duplicating workloads. Once the learning period completes (coverage
/// threshold met, or timeout), the loop schedules as normal: for every
/// desired app whose placements are missing, sized wrongly, or on dead
/// nodes, it runs the scheduler and commits a `SchedulingDecision`.
/// Nodes that never reported (`UnknownNode` corrections) are excluded
/// from placement until they do.
///
/// When an app's placement shortfall starts or clears, the loop records an
/// event in `events` (#702).
pub fn spawn_leader_scheduler(
    council: Arc<CouncilNode>,
    membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    aggregated_rx: watch::Receiver<AggregatedState>,
    settings: LeaderSchedulerSettings,
    readiness: Option<crate::bun::readiness::ReadinessTracker>,
    events: Option<Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
    shutdown: CancellationToken,
) -> super::capacity::CapacityAdmission {
    use crate::reconstruction::controller::ReconstructionController;
    use crate::reconstruction::types::ReconstructionPhase;

    let LeaderSchedulerSettings {
        dns_required,
        reconstruction: reconstruction_config,
        stale_node_grace,
        report_interval,
        drain_view,
        volume_transport,
    } = settings;
    let (admission, mut capacity_requests) = super::capacity::admission_channel();
    tokio::spawn(async move {
        let mut reconstruction = ReconstructionController::new(reconstruction_config);
        let mut was_leader = false;
        // The cordon record as this leader last saw it, for the timeline
        // (#2106). `None` until it first reads one as leader.
        let mut seen_cordons: Option<crate::cluster::cordon::Cordons> = None;
        // Each drain as this leader last saw it, for the timeline (#659).
        let mut seen_drains = crate::cluster::drain_events::DrainObserver::default();
        let mut seen_moves = crate::cluster::move_events::MoveObserver::default();
        let mut backlog_warning: Option<String> = None;
        if let Some(readiness) = &readiness {
            readiness
                .register(WITHDRAWAL_BACKLOG_SUBSYSTEM, false)
                .await;
            readiness.ready(WITHDRAWAL_BACKLOG_SUBSYSTEM).await;
        }
        // Which reports each node with a carried rollout step has sent
        // since this leader first saw the step (#3081). Leader-local: a new
        // leader starts it empty.
        let mut carried_reports =
            super::rollout::CarriedReports::for_report_interval(report_interval);
        // Why each replica a drain would move cold waits, as last logged.
        let mut cold_move_waits: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        // The rollout records this leader has seen committed, which it turns
        // into events (#3076). A new leader's first read is its baseline.
        let mut rollout_observer = super::rollout::RolloutObserver::default();
        // The resilience assessment in flight, if any (#631).
        let assessing = super::resilience::InFlight::default();
        let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
        // Runs a pass sooner when there's news (#3374). The tick is the
        // safety net, and keeps its own time.
        let mut wake =
            super::leader_wake::LeaderWake::new(aggregated_rx.clone(), council.app_spec_updates());
        'tick: loop {
            // Here rather than at the bottom: a pass has many ways to end.
            wake.end_pass();
            let capacity_request = tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => None,
                Some(request) = capacity_requests.recv() => Some(request),
                () = wake.woken() => None,
            };
            wake.begin_pass();
            // A question's pass answers it and places nothing.
            if capacity_request.is_none() {
                wake.take_news();
            }

            let is_leader = council.is_leader().await;
            // Leadership edges drive the reconstruction state machine.
            if is_leader && !was_leader {
                let alive_count = membership_rx
                    .borrow()
                    .iter()
                    .filter(|m| m.state == NodeState::Alive)
                    .count();
                reconstruction.on_leader_elected(alive_count);
                wake.elected();
            } else if !is_leader && was_leader {
                reconstruction.on_leader_lost();
                wake.deposed();
            }
            was_leader = is_leader;
            if !is_leader {
                carried_reports =
                    super::rollout::CarriedReports::for_report_interval(report_interval);
                rollout_observer = super::rollout::RolloutObserver::default();
                seen_cordons = None;
                seen_drains.forget();
                seen_moves.forget();
                // Only the leader judges the replicated ledger.
                withdrawal_ledger_gauge().clear();
                if backlog_warning.take().is_some()
                    && let Some(readiness) = &readiness
                {
                    readiness.ready(WITHDRAWAL_BACKLOG_SUBSYSTEM).await;
                }
                continue;
            }

            let desired = council.desired_state().await;
            record_rollout_events(&mut rollout_observer, &desired, events.as_ref()).await;
            let cordon_changes = cordon_changes_since(&mut seen_cordons, &desired.cordons);
            record_cordon_events(&cordon_changes, events.as_ref()).await;
            let mut members = membership_rx.borrow().clone();
            members.retain(|member| {
                !desired
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(&member.node_id.0)
            });
            let reports = aggregated_rx.borrow().clone();
            if aggregated_rx.has_changed().is_err()
                || reports.leadership_epoch != Some(council.current_term())
            {
                continue; // the maintainer has not published this leader's epoch yet
            }
            let live_members: HashSet<NodeId> = members
                .iter()
                .filter(|member| matches!(member.state, NodeState::Alive | NodeState::Suspect))
                .map(|member| member.node_id.clone())
                .collect();
            // `reports` is a copy, so no watch borrow is held across these
            // awaits.
            // A drain whose record has just gone gets a last look too.
            let drain_nodes: BTreeSet<String> = desired
                .drains
                .keys()
                .chain(seen_drains.remembered().map(|(node, _)| node))
                .cloned()
                .collect();
            let mut drain_activities = BTreeMap::new();
            for node in &drain_nodes {
                // Read live, right before the call: an answer heard in
                // another term isn't this leader's to vouch for (#3153).
                let term = council.current_term();
                let activity = drain_view
                    .activity(&desired, &reports, &live_members, &NodeId::new(node), term)
                    .await;
                drain_activities.insert(node.clone(), activity);
            }
            // Moves first: a drain's last move completing and the node
            // being drained can come in one tick, and read in that order.
            record_move_changes(
                &mut seen_moves,
                &desired.moves,
                unix_now_secs(),
                events.as_ref(),
            )
            .await;
            record_drain_changes(
                &mut seen_drains,
                &desired,
                &drain_activities,
                unix_now_secs(),
                events.as_ref(),
            )
            .await;

            let alive_names: HashSet<&str> = members
                .iter()
                .filter(|member| member.state == NodeState::Alive)
                .map(|member| member.node_id.0.as_str())
                .collect();
            // A stopped node can never confirm a withdrawal. Once its view
            // lease has certainly run out, stop waiting for it (Z6.7).
            let discharged = super::consumer::discharge_lapsed_consumers(
                &council,
                &alive_names,
                crate::onion::lease::CONSUMER_DISCHARGE_AFTER,
            )
            .await;
            let desired = if discharged.is_empty() {
                desired
            } else {
                council.desired_state().await
            };
            withdrawal_ledger_gauge().record(&desired.endpoint_withdrawals);
            let warning = withdrawal_backlog_warning(&desired.endpoint_withdrawals, &alive_names);
            if warning != backlog_warning {
                if let Some(readiness) = &readiness {
                    match &warning {
                        Some(message) => {
                            readiness
                                .degraded(WITHDRAWAL_BACKLOG_SUBSYSTEM, message.clone())
                                .await
                        }
                        None => readiness.ready(WITHDRAWAL_BACKLOG_SUBSYSTEM).await,
                    }
                }
                if let Some(message) = &warning {
                    crate::diag!("scheduler: {message}");
                }
                backlog_warning = warning;
            }

            // Whether this tick wrote to the council before it plans: the
            // pass must then be planned from state read after those writes.
            let mut wrote = false;
            // Publish the cluster endpoint catalogue every tick the backends
            // change (12b.4). This runs before the learning-period gate below:
            // cross-node resolution shouldn't wait for a fresh leader to finish
            // reconstructing placements — the reports already say what's
            // running where, and a stale catalogue is worse than an early one.
            let catalog = match build_endpoint_catalog(&members, &reports, &desired) {
                Ok(catalog) => Some(catalog),
                Err(error) => {
                    crate::diag!("scheduler: failed to allocate endpoint catalogue: {error}");
                    None
                }
            };
            if let Some(publication) =
                catalog.and_then(|catalog| endpoint_publication(&desired, catalog))
            {
                wrote = true;
                match council
                    .write_within(SCHEDULER_WRITE_TIMEOUT, publication)
                    .await
                {
                    // A committed request can still be refused by the state
                    // machine. Only committed catalogue state suppresses retry.
                    Ok(CouncilResponse::Applied { .. }) => {}
                    Ok(response) => {
                        crate::diag!("scheduler: endpoint catalogue was not applied: {response:?}");
                    }
                    Err(e) => crate::diag!("scheduler: failed to publish endpoint catalogue: {e}"),
                }
            }

            // An app whose current spec now runs healthy on every node it's
            // placed on has finished rolling out: it becomes the newest
            // rollback target, and the spec the next rollout holds nodes on
            // (#692).
            for (app_id, spec) in super::rollout::newly_released(&desired, &reports) {
                let released = RaftRequest::RolloutReleased {
                    app_id: app_id.clone(),
                    spec: Box::new(spec),
                };
                wrote = true;
                match council
                    .write_within(SCHEDULER_WRITE_TIMEOUT, released)
                    .await
                {
                    Ok(CouncilResponse::Refused { reason }) => {
                        crate::diag!("scheduler: rollout of {app_id} not recorded: {reason}");
                    }
                    Ok(_) => {}
                    Err(e) => crate::diag!("scheduler: failed to record rollout of {app_id}: {e}"),
                }
            }

            let alive: Vec<NodeId> = members
                .iter()
                .filter(|m| m.state == NodeState::Alive)
                .map(|m| m.node_id.clone())
                .collect();
            if alive.is_empty() {
                continue;
            }

            // Learning period: feed reports in, check the timeout, and
            // do NOT schedule until reconstruction reaches Active. This
            // is the L4 gate — a fresh leader waits for workers to report
            // what they're actually running before it schedules, so it
            // never re-places an app that's already running but hasn't
            // reported yet. Once Active, scheduling proceeds over all
            // alive nodes; a node that reports late is simply picked up
            // by the ordinary scheduler on a later tick.
            if reconstruction.phase() != ReconstructionPhase::Active {
                reconstruction.on_report_received(&reports, &desired, &alive);
                reconstruction.check_timeout(&desired, &alive, &reports);
                if reconstruction.phase() != ReconstructionPhase::Active {
                    continue; // still learning — hold off on scheduling
                }
            }

            // Advance every rolling app's cluster-wide rollout (#1776): start
            // a superseding one, finish the steps whose nodes are done, and
            // grant new steps within the app's budget. They're committed
            // before any node is handed the spec, so a new leader finds the
            // same steps and doesn't spend the budget twice. After the
            // learning period: a fresh leader grants nothing until it has
            // heard what the nodes run.
            let advances = super::rollout::rollout_advances(
                &desired,
                &reports,
                tokio::time::Instant::now(),
                unix_now_ms(),
                &mut carried_reports,
            );
            if !advances.is_empty() {
                wrote = true;
                for advance in &advances {
                    crate::diag!("scheduler: {}", super::rollout::describe_advance(advance));
                }
                let request = RaftRequest::RolloutsAdvanced { advances };
                match council.write_within(SCHEDULER_WRITE_TIMEOUT, request).await {
                    // Some apps' advances may still have applied.
                    Ok(CouncilResponse::Refused { reason }) => {
                        crate::diag!("scheduler: {reason}");
                    }
                    Ok(_) => {}
                    // It may still commit: the events come from the record
                    // whenever it does (#3076).
                    Err(e) => crate::diag!("scheduler: failed to advance rollouts: {e}"),
                }
                let after = council.desired_state().await;
                record_rollout_events(&mut rollout_observer, &after, events.as_ref()).await;
            }

            let alive: HashSet<NodeId> = alive.into_iter().collect();

            // Drains started with `--move-volumes` move their volume apps
            // cold (#657): request the moves before the pass, which keeps
            // each replica where it is until its move hands it on.
            let cold_moves = {
                let mut cache = build_cluster_cache(&members, &reports);
                crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
                crate::cluster::drain::cold_move_plan(
                    &desired,
                    &cache,
                    &alive,
                    volume_transport,
                    dns_required,
                    unix_now_ms(),
                )
            };
            // Why a replica waits is logged when it changes, not every pass.
            let waits: std::collections::BTreeMap<String, String> = cold_moves
                .waiting
                .iter()
                .map(|wait| (wait.replica.to_string(), wait.reason.clone()))
                .collect();
            for (replica, reason) in &waits {
                if cold_move_waits.get(replica) != Some(reason) {
                    crate::diag!("scheduler: a drain's cold move of {replica} waits: {reason}");
                }
            }
            cold_move_waits = waits;
            // What the leader decided about them, for the timeline (#659).
            let mut targets_chosen = Vec::new();
            let no_target = cold_moves.waiting;
            for (change, choice) in cold_moves.requests.into_iter().zip(cold_moves.choices) {
                wrote = true;
                let request = RaftRequest::Move(Box::new(change));
                match council.write_within(SCHEDULER_WRITE_TIMEOUT, request).await {
                    Ok(CouncilResponse::Refused { reason }) => {
                        crate::diag!("scheduler: a drain's cold move was refused: {reason}");
                    }
                    Ok(_) => {
                        crate::diag!("scheduler: requested a drain's cold move");
                        targets_chosen.push(choice);
                    }
                    Err(error) => {
                        crate::diag!("scheduler: could not request a drain's cold move: {error}");
                    }
                }
            }

            // A pass is admitted only against the log position it was
            // planned from, and the catalogue and rollout writes above moved
            // it. Planned from the state read before them, the pass would be
            // refused by the scheduler's own writes (#2369), and they change
            // what it plans from (a released rollout), so read it again.
            let mut desired = if wrote {
                council.desired_state().await
            } else {
                desired
            };
            record_move_decisions(
                &mut seen_moves,
                &targets_chosen,
                &no_target,
                &desired.moves,
                unix_now_secs(),
                events.as_ref(),
            )
            .await;
            let mut capacity_request = capacity_request;
            let mut plans = 0;
            let (quota_blocked, unschedulable, cordoned_out) = loop {
                plans += 1;
                let looked_at = std::time::Instant::now();
                // Build the cache ONCE per pass, mark the cordoned nodes, and
                // plan every app against a single mutable reservation view so
                // apps planned in the same pass reserve against each other. The
                // old code rebuilt a fresh cache per app, so two apps that
                // together exceeded one node's headroom both landed on it — a
                // cache you rebuild per decision is a cache that lies between
                // decisions (CP8).
                let mut cache = build_cluster_cache(&members, &reports);
                if cache.node_count() == 0 {
                    // No node has reported capacity yet; scheduling against
                    // unknown capacity would place blindly.
                    continue 'tick;
                }
                crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);

                let pass_members = PassMembers {
                    unheard: unheard_nodes(&alive, &reports, stale_node_grace),
                    suspect: nodes_in_state(&members, NodeState::Suspect),
                    lapsed: lapsed_nodes(&alive, &reports, stale_node_grace),
                    alive: alive.clone(),
                };
                // A forecast (#1682) plans from the view the real pass starts
                // from, and costs this tick one pass: the real one runs on the
                // next tick.
                let admit = match capacity_request.take() {
                    Some(super::capacity::SchedulerRequest::Forecast(request)) => {
                        let forecast = forecast_pass(
                            cache,
                            &desired,
                            &pass_members,
                            dns_required,
                            &request.apps,
                        );
                        let _ = request.response.send(Ok(forecast));
                        continue 'tick;
                    }
                    Some(super::capacity::SchedulerRequest::MoveFit(request)) => {
                        let fit = move_fit(
                            cache,
                            &desired,
                            dns_required,
                            &request.app_id,
                            &request.target,
                        );
                        let _ = request.response.send(fit);
                        continue 'tick;
                    }
                    Some(super::capacity::SchedulerRequest::Resilience(request)) => {
                        // Copied out of the watch in one statement: never
                        // hold its borrow (CLAUDE.md, #1273).
                        let voters = council_voters(&council.metrics().borrow());
                        let stale = stale_for_assessment(&members, &pass_members, &cache);
                        // One what-if pass per node and failure domain is
                        // CPU work, so it runs off the runtime and this tick
                        // goes on to the next. A question asked while one
                        // runs waits for that one.
                        let inputs = super::resilience::Inputs {
                            cache,
                            desired,
                            members: pass_members,
                            dns_required,
                            voters,
                            stale,
                            now_unix_ms: unix_now_ms(),
                            fencing: crate::standby::failover::fencing_map(
                                &reports,
                                tokio::time::Instant::now(),
                            ),
                        };
                        super::resilience::answer(&assessing, request.response, inputs).await;
                        continue 'tick;
                    }
                    Some(super::capacity::SchedulerRequest::Admit(request)) => Some(*request),
                    None => None,
                };

                // Quotas come from desired-state namespaces (12b.2 T6). A
                // cluster with no declared namespace budgets gets an empty
                // ledger that admits everything; declaring a namespace with a
                // CPU/memory/replica cap now rejects over-budget placements at
                // deploy time, with the reason surfaced through the log.
                let mut quotas = crate::meat::quota::ledger_from_namespaces(&desired.namespaces);

                let PassPlan {
                    decisions,
                    quota_blocked,
                    unschedulable,
                    provenance,
                    drain_moves,
                    cordoned_out,
                    deferred,
                    mut home_problems,
                } = plan_pass(
                    &mut cache,
                    &desired,
                    &pass_members,
                    &mut quotas,
                    dns_required,
                );

                if let Some(request) = admit {
                    use super::capacity::CapacityAdmissionError;
                    use crate::meat::scheduler::{ScheduleError, Scheduler};

                    let ready = !has_stale_member(&members, &reports)
                        && members
                            .iter()
                            .all(|member| member.state == NodeState::Alive)
                        && cache.node_count() == alive.len()
                        && cache.nodes().all(|node| {
                            node.ready
                                && (!dns_required || node.capabilities.dns.can_resolve_internal())
                        });
                    let result = if !ready {
                        Err(CapacityAdmissionError::Unavailable(
                            "every member needs fresh, ready placement evidence".into(),
                        ))
                    } else if desired.apps.contains_key(&request.app_id) {
                        Err(CapacityAdmissionError::Rejected(
                            ScheduleError::InvalidSpec {
                                reason: "capacity admission requires a new app".into(),
                            },
                        ))
                    } else if let Err(error) = quotas.try_admit(
                        &request.app_id.namespace,
                        &scheduler_resources(&request.spec),
                        1,
                        true,
                    ) {
                        Err(CapacityAdmissionError::Rejected(
                            ScheduleError::QuotaExceeded {
                                namespace: request.app_id.namespace.clone(),
                                detail: error.to_string(),
                            },
                        ))
                    } else {
                        Scheduler::new(cache)
                            .with_dns_required(dns_required)
                            .schedule_app(&request.app_id, &request.spec)
                            .map(|_| ())
                            .map_err(CapacityAdmissionError::Rejected)
                    };
                    let _ = request.response.send(result);
                    continue 'tick;
                }

                if deferred > 0 {
                    crate::diag!(
                        "scheduler: placement pass is full; {deferred} apps wait for the next pass"
                    );
                }

                // What the pass found wrong with volume homes stays in this
                // leader's memory, for `GET /v1/diagnostics/apps` (#3485). It
                // writes nothing: a pass that only waits commits no entry.
                let unheard_secs = drain_view.labels_unheard_secs().await;
                home_problem::fill_unheard_secs(&mut home_problems, &unheard_secs);
                let previous = council.last_look_at_homes();
                for line in home_problem::news(previous.as_deref(), &home_problems) {
                    crate::diag!("scheduler: {line}");
                }
                // `reports` was checked against the current term above.
                if let Some(term) = reports.leadership_epoch {
                    council.keep_look_at_homes(home_problem::LastLook::new(
                        term,
                        looked_at,
                        home_problems,
                    ));
                }

                // A pass owns one original revision, even if unrelated entries
                // commit while we plan. Refreshing it would admit a stale plan,
                // so a refusal for a changed revision replans from a fresh
                // read instead, a bounded number of times in the tick: each
                // try plans from scratch, never resends the old plan.
                let live: HashSet<NodeId> = membership_rx
                    .borrow()
                    .iter()
                    .filter(|m| matches!(m.state, NodeState::Alive | NodeState::Suspect))
                    .map(|m| m.node_id.clone())
                    .collect();
                let left = added_on_a_node_that_left(&decisions, &desired.scheduling, &live);
                if let Some((app_id, placement)) = left {
                    crate::diag!(
                        "scheduler: placement pass held back: {} left while {app_id} replica {} \
                         was being placed on it; the next pass plans without it",
                        placement.node_id.0,
                        placement.ordinal
                    );
                } else if !decisions.is_empty() {
                    match tokio::time::timeout(
                        SCHEDULER_WRITE_TIMEOUT,
                        council.write(RaftRequest::SchedulingDecisions {
                            expected_log_id: desired.last_applied_log,
                            decisions,
                        }),
                    )
                    .await
                    {
                        Ok(Ok(crate::council::types::CouncilResponse::Refused { reason }))
                            if reason == crate::meat::types::PASS_REVISION_CHANGED
                                && plans < MAX_PASS_PLANS =>
                        {
                            desired = council.desired_state().await;
                            continue;
                        }
                        Ok(Ok(crate::council::types::CouncilResponse::Refused { reason })) => {
                            crate::diag!("scheduler: placement pass refused: {reason}")
                        }
                        Ok(Err(error)) => {
                            crate::diag!("scheduler: failed to commit placement pass: {error}")
                        }
                        Err(_) => crate::diag!(
                            "scheduler: placement acknowledgement timed out; outcome unknown; next tick replans from committed state"
                        ),
                        // Committed: say why each app's new replicas went where
                        // they did, once, where the decision was made.
                        Ok(Ok(_)) => {
                            record_pass_events(provenance, drain_moves, events.as_ref()).await
                        }
                    }
                }
                break (quota_blocked, unschedulable, cordoned_out);
            };
            // Why an app isn't placed is durable council state, so any node
            // can answer `relish status`. Written only when it changes.
            if let Some(update) = quota_blocked_update(&desired.quota_blocked, &quota_blocked) {
                match council.write_within(SCHEDULER_WRITE_TIMEOUT, update).await {
                    Ok(_) => {
                        let blocked = quota_blocked_events(&desired.quota_blocked, &quota_blocked);
                        record_placement_events(blocked, events.as_ref()).await
                    }
                    Err(e) => crate::diag!("scheduler: failed to record quota-blocked apps: {e}"),
                }
            }
            // A short app is logged and raised as an event when its shortfall
            // starts, changes or clears, not every tick (#702).
            let changes = shortfall_changes(&desired.unschedulable, &unschedulable, &desired);
            if let Some(update) = unschedulable_update(&desired.unschedulable, &unschedulable) {
                match council.write_within(SCHEDULER_WRITE_TIMEOUT, update).await {
                    Ok(_) => {
                        let short = shortfall_events(&changes, &desired, &alive, &cordoned_out);
                        record_placement_events(short, events.as_ref()).await
                    }
                    Err(e) => crate::diag!("scheduler: failed to record unschedulable apps: {e}"),
                }
            }
            // A recovery's hold ends once its home runs the app, proving it
            // has the volume, or the app has left that home (#3309).
            if let Some(release) =
                crate::cluster::volume_hold::hold_releases(&desired, &reports.reports)
                && let Err(e) = council.write_within(SCHEDULER_WRITE_TIMEOUT, release).await
            {
                crate::diag!("scheduler: failed to release recovery volume holds: {e}");
            }
        }
    });
    admission
}

/// Whether `target` can take one more replica of `app` (#3099): `cache` as
/// the real pass starts from it, with every committed placement reserved,
/// and every replica moving in before activation reserved on its target,
/// judged as the pass judges any node. A move checks its target with it
/// when it's requested, so a target that can't run the replica refuses
/// the move rather than failing to start it after activation.
///
/// It's stricter than the pass in one way (#3099 review, F3): the pass may
/// place a replica in room only job work holds, since job work yields to an
/// app (#1967), and this counts that room as taken. It never admits what
/// the pass would refuse. Each question costs the scheduling loop one tick,
/// as a forecast does (F4); moves are admin-only and rare, but a drain that
/// asks in bulk should ask once for all its targets.
pub fn move_fit(
    mut cache: ClusterStateCache,
    desired: &crate::council::types::DesiredState,
    dns_required: bool,
    app: &crate::meat::types::AppId,
    target: &NodeId,
) -> Result<(), super::capacity::MoveFitError> {
    reserve_for_moves(&mut cache, desired);
    reserved_move_fit(&cache, desired, dns_required, app, target)
}

/// Reserve in `cache` what [`move_fit`] counts as taken: every committed
/// placement, and every replica moving in before activation on its target.
pub fn reserve_for_moves(
    cache: &mut ClusterStateCache,
    desired: &crate::council::types::DesiredState,
) {
    crate::meat::admission::reserve_commitments(cache, desired);
    // A replica moving in is committed to its source until activation, so
    // reserve it on its target too: two moves to one tight node can't both
    // fit (#3099 review, F2).
    for record in desired.moves.live() {
        if record.phase.activated() {
            continue;
        }
        reserve_move_target(cache, desired, &record.replica, &record.target);
    }
}

/// Reserve one replica of a move on its target, as [`reserve_for_moves`]
/// does for every live move.
pub fn reserve_move_target(
    cache: &mut ClusterStateCache,
    desired: &crate::council::types::DesiredState,
    replica: &crate::moves::Replica,
    target: &NodeId,
) {
    if let Some(moving) = desired.apps.get(&replica.app) {
        cache.reserve_committed_instance(
            target,
            &replica.app,
            replica.ordinal,
            scheduler_resources(moving),
        );
    }
}

/// [`move_fit`] against a cache [`reserve_for_moves`] has already
/// reserved, so a caller judging many targets builds it once.
pub fn reserved_move_fit(
    cache: &ClusterStateCache,
    desired: &crate::council::types::DesiredState,
    dns_required: bool,
    app: &crate::meat::types::AppId,
    target: &NodeId,
) -> Result<(), super::capacity::MoveFitError> {
    use super::capacity::MoveFitError;
    let spec = desired
        .apps
        .get(app)
        .ok_or_else(|| MoveFitError::NoApp(app.clone()))?;
    let requirements = crate::meat::filter::WorkloadRequirements::for_app(spec, dns_required);
    let refusal = match cache.get_node(target) {
        None => Some(crate::meat::filter::NodeRefusal::Unreported),
        Some(node) => crate::meat::filter::node_refusal(&requirements, cache, node),
    };
    match refusal {
        None => Ok(()),
        Some(reason) => Err(MoveFitError::Unfit {
            app: app.clone(),
            target: target.clone(),
            reason: Box::new(reason),
        }),
    }
}

/// The scheduler's dry run for a proposal (#1682): the placement pass run
/// over a copy of `desired` with `apps` as the proposal would leave them,
/// from `cache` as the real pass starts from it. For each app, the nodes
/// its new placements would go to, and how many instances it couldn't
/// place beyond any it was already short of. Nothing is reserved or
/// committed; this is the same pure function the real pass is, so the
/// forecast and the placement agree unless the cluster changes between
/// them.
pub fn forecast_pass(
    mut cache: ClusterStateCache,
    desired: &crate::council::types::DesiredState,
    members: &PassMembers,
    dns_required: bool,
    apps: &[super::capacity::ForecastApp],
) -> Vec<(crate::meat::types::AppId, super::capacity::AppForecast)> {
    let mut changed = desired.clone();
    for app in apps {
        match &app.spec {
            Some(spec) => {
                changed.apps.insert(app.app_id.clone(), spec.clone());
            }
            None => {
                changed.apps.remove(&app.app_id);
                changed.scheduling.remove(&app.app_id);
            }
        }
        if app.stopped {
            changed.stopped_apps.insert(app.app_id.clone());
        } else {
            changed.stopped_apps.remove(&app.app_id);
        }
    }
    let mut quotas = crate::meat::quota::ledger_from_namespaces(&changed.namespaces);
    let plan = plan_pass(&mut cache, &changed, members, &mut quotas, dns_required);
    apps.iter()
        .map(|app| {
            let id = &app.app_id;
            let previous = desired.scheduling.get(id);
            let previous_ordinals: HashSet<u32> = previous
                .into_iter()
                .flatten()
                .map(|placement| placement.ordinal)
                .collect();
            let nodes = plan
                .decisions
                .iter()
                .filter(|decision| &decision.app_id == id)
                .flat_map(|decision| &decision.placements)
                .filter(|placement| !previous_ordinals.contains(&placement.ordinal))
                .map(|placement| placement.node_id.clone())
                .collect();
            let already_short = desired
                .unschedulable
                .get(id)
                .map_or(0, |short| short.wanted.saturating_sub(short.placed));
            let mut forecast = super::capacity::AppForecast {
                nodes,
                ..Default::default()
            };
            if let Some(blocked) = plan.quota_blocked.get(id) {
                let fixed = |spec: Option<&AppSpec>, stopped: bool| match spec.map(|s| s.replicas) {
                    Some(Replicas::Fixed(count)) if !stopped => count,
                    _ => 0,
                };
                let wanted = fixed(app.spec.as_ref(), app.stopped);
                let placed = u32::try_from(previous.map_or(0, Vec::len)).unwrap_or(u32::MAX);
                // What the quota already kept out before this change isn't
                // this change's to answer for, as `already_short` below.
                let already_blocked = if desired.quota_blocked.contains_key(id) {
                    fixed(desired.apps.get(id), desired.stopped_apps.contains(id))
                        .saturating_sub(placed)
                } else {
                    0
                };
                forecast.unplaced = wanted
                    .saturating_sub(placed)
                    .saturating_sub(already_blocked);
                forecast.reason = Some(blocked.to_string());
            } else if let Some(short) = plan.unschedulable.get(id) {
                forecast.unplaced = short
                    .wanted
                    .saturating_sub(short.placed)
                    .saturating_sub(already_short);
                forecast.reason = Some(short.reason.to_string());
            }
            if forecast.unplaced == 0 {
                forecast.reason = None;
            }
            (id.clone(), forecast)
        })
        .collect()
}

/// Plan placements for one scheduling tick against a single mutable
/// reservation cache, with every alive node fresh, for tests that only
/// look at the decisions.
#[cfg(test)]
fn plan_scheduling_pass(
    cache: &mut ClusterStateCache,
    desired: &crate::council::types::DesiredState,
    alive: &HashSet<NodeId>,
    quotas: &mut crate::meat::quota::QuotaLedger,
) -> Vec<crate::meat::types::SchedulingDecision> {
    plan_scheduling_pass_with_dns(
        cache,
        desired,
        alive,
        &HashSet::new(),
        quotas,
        false,
        &HashSet::new(),
    )
}

/// The placements a pass decided on, for tests that only look at those.
#[cfg(test)]
fn plan_scheduling_pass_with_dns(
    cache: &mut ClusterStateCache,
    desired: &crate::council::types::DesiredState,
    alive: &HashSet<NodeId>,
    suspect: &HashSet<NodeId>,
    quotas: &mut crate::meat::quota::QuotaLedger,
    dns_required: bool,
    unheard: &HashSet<NodeId>,
) -> Vec<crate::meat::types::SchedulingDecision> {
    let members = PassMembers {
        alive: alive.clone(),
        suspect: suspect.clone(),
        unheard: unheard.clone(),
        lapsed: HashSet::new(),
    };
    plan_pass(cache, desired, &members, quotas, dns_required).decisions
}

/// What gossip and the reports say about the cluster's members, for one
/// scheduling pass.
#[derive(Debug, Clone, Default)]
pub struct PassMembers {
    /// Members gossip lists as alive.
    pub alive: HashSet<NodeId>,
    /// Members gossip suspects: they missed a probe but may refute it.
    pub suspect: HashSet<NodeId>,
    /// Alive members whose state report arrived but whose readiness or
    /// capability report hasn't yet, or that are still starting (see
    /// [`unheard_nodes`]).
    pub unheard: HashSet<NodeId>,
    /// Alive members whose reports went stale longer than the stale-node
    /// grace ago (see [`lapsed_nodes`]). Their placements move.
    pub lapsed: HashSet<NodeId>,
}

/// What one scheduling pass decided.
#[derive(Debug, Default)]
pub struct PassPlan {
    /// Placements to commit.
    pub decisions: Vec<crate::meat::types::SchedulingDecision>,
    /// Apps the pass refused to place because their namespace quota has no
    /// room, with the reason. Ordered so the Raft write is deterministic.
    pub quota_blocked: BTreeMap<crate::meat::types::AppId, crate::meat::quota::QuotaError>,
    /// Fixed-size apps the pass placed only part of, with how many and why
    /// (#702). Ordered so the Raft write is deterministic.
    pub unschedulable: BTreeMap<crate::meat::types::AppId, crate::meat::types::Unschedulable>,
    /// Why each app in `decisions` went where it did: the decision the
    /// leader records once the placements commit.
    pub provenance: BTreeMap<crate::meat::types::AppId, crate::bun::decisions::Decision>,
    /// The replicas each decision stops because a drain moved them off
    /// their node (#659), recorded with the placements like `provenance`.
    pub drain_moves: BTreeMap<crate::meat::types::AppId, DrainMoved>,
    /// For each app the pass left short, the cordoned nodes that could
    /// otherwise have run it, as [`cordoned_evidence`] words them; an app
    /// no cordon held back isn't here (#659).
    pub cordoned_out: BTreeMap<crate::meat::types::AppId, String>,
    /// Apps that needed a decision but didn't fit in this pass, because it
    /// reached [`crate::meat::types::MAX_PASS_DECISIONS`] or
    /// [`crate::meat::types::MAX_PASS_PLACEMENTS`]. The next pass plans them
    /// (#2366).
    pub deferred: usize,
    /// For each app with a managed volume the pass judged, what's wrong with
    /// a node that holds one (#3485). An app it put off to the next pass
    /// isn't here. The leader keeps this in memory and never commits it.
    pub(crate) home_problems: super::home_problem::Judged,
}

/// The `QuotaBlocked` write that brings the recorded reasons in line with
/// what this pass found, or `None` when they already match.
///
/// The leader plans a pass every tick, and an over-quota app stays blocked
/// for as long as nobody changes the quota or the app. Writing the same set
/// every tick would grow the Raft log for nothing, so only a change is
/// proposed.
fn quota_blocked_update(
    recorded: &HashMap<crate::meat::types::AppId, crate::meat::quota::QuotaError>,
    planned: &BTreeMap<crate::meat::types::AppId, crate::meat::quota::QuotaError>,
) -> Option<RaftRequest> {
    let unchanged = recorded.len() == planned.len()
        && planned
            .iter()
            .all(|(app_id, reason)| recorded.get(app_id) == Some(reason));
    if unchanged {
        return None;
    }
    Some(RaftRequest::QuotaBlocked {
        blocked: planned
            .iter()
            .map(|(app_id, reason)| (app_id.clone(), reason.clone()))
            .collect(),
    })
}

/// The `Unschedulable` write that brings the recorded short apps in line
/// with what this pass found, or `None` when they already match. Like
/// [`quota_blocked_update`], a steady short app writes nothing.
fn unschedulable_update(
    recorded: &HashMap<crate::meat::types::AppId, crate::meat::types::Unschedulable>,
    planned: &BTreeMap<crate::meat::types::AppId, crate::meat::types::Unschedulable>,
) -> Option<RaftRequest> {
    let unchanged = recorded.len() == planned.len()
        && planned
            .iter()
            .all(|(app_id, short)| recorded.get(app_id) == Some(short));
    if unchanged {
        return None;
    }
    Some(RaftRequest::Unschedulable {
        apps: planned
            .iter()
            .map(|(app_id, short)| (app_id.clone(), *short))
            .collect(),
    })
}

/// How an app's placement shortfall changed between the recorded set and a
/// pass.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ShortfallChange {
    /// The app has just become short.
    Started(crate::meat::types::AppId, crate::meat::types::Unschedulable),
    /// The app is still short, with a different count or reason.
    Changed(crate::meat::types::AppId, crate::meat::types::Unschedulable),
    /// Every replica of the app is placed again.
    Cleared(crate::meat::types::AppId),
}

impl std::fmt::Display for ShortfallChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShortfallChange::Started(app_id, short) | ShortfallChange::Changed(app_id, short) => {
                write!(f, "cannot place every replica of {app_id}: {short}")
            }
            ShortfallChange::Cleared(app_id) => write!(f, "every replica of {app_id} is placed"),
        }
    }
}

/// What changed between the recorded short apps and this pass's: apps that
/// became short or changed, then apps that cleared, each in app order. The
/// leader logs each change once, and raises an event when an app starts or
/// stops being short, instead of logging every tick. An app that left
/// desired state isn't "cleared": it's gone.
fn shortfall_changes(
    recorded: &HashMap<crate::meat::types::AppId, crate::meat::types::Unschedulable>,
    planned: &BTreeMap<crate::meat::types::AppId, crate::meat::types::Unschedulable>,
    desired: &crate::council::types::DesiredState,
) -> Vec<ShortfallChange> {
    let mut changes: Vec<ShortfallChange> = planned
        .iter()
        .filter_map(|(app_id, short)| match recorded.get(app_id) {
            None => Some(ShortfallChange::Started(app_id.clone(), *short)),
            Some(before) if before != short => {
                Some(ShortfallChange::Changed(app_id.clone(), *short))
            }
            Some(_) => None,
        })
        .collect();
    let mut cleared: Vec<&crate::meat::types::AppId> = recorded
        .keys()
        .filter(|app_id| !planned.contains_key(*app_id) && desired.apps.contains_key(*app_id))
        .collect();
    cleared.sort();
    changes.extend(
        cleared
            .into_iter()
            .map(|app_id| ShortfallChange::Cleared(app_id.clone())),
    );
    changes
}

/// One placement event the leader records, with its decision when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlacementEvent {
    app_id: crate::meat::types::AppId,
    severity: crate::bun::events::EventSeverity,
    message: String,
    details: BTreeMap<String, String>,
}

/// Log each change in which apps are short, and the event to record when one
/// starts or stops being short: a start carries its `placement.short`
/// decision.
///
/// An app whose only missing replicas are the ones the scheduler keeps on a
/// node that isn't `alive` isn't short: it can't move them, but they may
/// still run. Its event says the app is unknown on that node, with why it
/// can't move as the detail, and its decision names the node under
/// `unreachable`, as every reader of the app says it (#2867).
fn shortfall_events(
    changes: &[ShortfallChange],
    desired: &crate::council::types::DesiredState,
    alive: &HashSet<NodeId>,
    cordoned_out: &BTreeMap<crate::meat::types::AppId, String>,
) -> Vec<PlacementEvent> {
    use crate::bun::events::EventSeverity;

    let mut events = Vec::new();
    for change in changes {
        crate::diag!("scheduler: {change}");
        let (app_id, severity, message, details) = match change {
            ShortfallChange::Started(app_id, short) => {
                let reason = serde_json::to_value(short.reason)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default();
                let mut decision = crate::bun::decisions::Decision::new("placement.short")
                    .with("reason", reason)
                    .with("placed", short.placed)
                    .with("wanted", short.wanted);
                if let Some(cordoned) = cordoned_out.get(app_id) {
                    decision = decision.with("cordoned", cordoned);
                }
                let unreachable = kept_on_unreachable(desired, app_id, short, alive);
                let message = if unreachable.is_empty() {
                    change.to_string()
                } else {
                    let nodes: Vec<&str> = unreachable.keys().map(String::as_str).collect();
                    decision = decision.with("unreachable", nodes.join(","));
                    unknown_message(app_id, short, &unreachable)
                };
                (
                    app_id,
                    EventSeverity::Warning,
                    message,
                    decision.into_details(),
                )
            }
            ShortfallChange::Cleared(app_id) => (
                app_id,
                EventSeverity::Info,
                change.to_string(),
                BTreeMap::new(),
            ),
            ShortfallChange::Changed(..) => continue,
        };
        events.push(PlacementEvent {
            app_id: app_id.clone(),
            severity,
            message,
            details,
        });
    }
    events
}

/// The replicas of `app_id` the scheduler keeps on nodes that aren't
/// `alive` (nor retired), by node, when they're all `short` lacks;
/// otherwise none (#2867).
fn kept_on_unreachable(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
    short: &crate::meat::types::Unschedulable,
    alive: &HashSet<NodeId>,
) -> BTreeMap<String, u32> {
    let mut kept: BTreeMap<String, u32> = BTreeMap::new();
    for placement in desired.scheduling.get(app_id).into_iter().flatten() {
        let node = &placement.node_id;
        if alive.contains(node)
            || desired
                .security_state
                .crl
                .retired_nodes
                .contains_key(&node.0)
        {
            continue;
        }
        *kept.entry(node.0.clone()).or_insert(0) += 1;
    }
    let held = kept
        .values()
        .fold(0u32, |sum, count| sum.saturating_add(*count));
    if held == 0 || held < short.wanted.saturating_sub(short.placed) {
        return BTreeMap::new();
    }
    kept
}

/// `ledger is unknown: 1 replica on gym-3, which the leader can't reach;
/// can't move it elsewhere: no ready node has its required labels`.
fn unknown_message(
    app_id: &crate::meat::types::AppId,
    short: &crate::meat::types::Unschedulable,
    unreachable: &BTreeMap<String, u32>,
) -> String {
    let held = unreachable
        .values()
        .fold(0u32, |sum, count| sum.saturating_add(*count));
    let nodes: Vec<String> = unreachable
        .iter()
        .map(|(node, count)| {
            let replicas = if *count == 1 {
                "1 replica".to_string()
            } else {
                format!("{count} replicas")
            };
            format!("{replicas} on {node}")
        })
        .collect();
    let them = if held == 1 { "it" } else { "them" };
    format!(
        "{app_id} is unknown: {}, which the leader can't reach; can't move {them} elsewhere: {}",
        nodes.join(", "),
        short.reason
    )
}

/// The events for apps whose namespace quota newly has no room for them,
/// each with its `placement.quota_blocked` decision.
fn quota_blocked_events(
    recorded: &HashMap<crate::meat::types::AppId, crate::meat::quota::QuotaError>,
    planned: &BTreeMap<crate::meat::types::AppId, crate::meat::quota::QuotaError>,
) -> Vec<PlacementEvent> {
    planned
        .iter()
        .filter(|(app_id, reason)| recorded.get(*app_id) != Some(*reason))
        .map(|(app_id, reason)| PlacementEvent {
            app_id: app_id.clone(),
            severity: crate::bun::events::EventSeverity::Warning,
            message: format!("cannot place {app_id}: {reason}"),
            details: crate::bun::decisions::Decision::new("placement.quota_blocked")
                .with("reason", reason)
                .into_details(),
        })
        .collect()
}

/// The events for committed placements, each with the decision that says
/// why the new replicas went where they did.
fn provenance_events(
    provenance: BTreeMap<crate::meat::types::AppId, crate::bun::decisions::Decision>,
) -> Vec<PlacementEvent> {
    provenance
        .into_iter()
        .map(|(app_id, decision)| {
            let details = decision.into_details();
            let placed: Vec<String> = details
                .iter()
                .filter(|(key, _)| key.contains("__"))
                .map(|(key, value)| {
                    let node = value.split(':').next().unwrap_or(value);
                    format!("{key} on {node}")
                })
                .collect();
            PlacementEvent {
                message: format!("placed {app_id}: {}", placed.join(", ")),
                app_id,
                severity: crate::bun::events::EventSeverity::Info,
                details,
            }
        })
        .collect()
}

/// Record, on this node, the rollout events between the last committed
/// record the leader read and `desired` (#3076): read from the record, so
/// an advance whose write timed out and committed later still has its
/// events.
async fn record_rollout_events(
    observer: &mut super::rollout::RolloutObserver,
    desired: &crate::council::types::DesiredState,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    let found = observer.observe(desired);
    let Some(events) = events else {
        return;
    };
    if found.is_empty() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let mut store = events.write().await;
    for (app_id, event) in found {
        store.record_with_details(
            now,
            crate::bun::events::EventKind::Deploy,
            crate::bun::events::EventSeverity::Info,
            Some(app_id.name.clone()),
            Some(app_id.namespace.clone()),
            event.node,
            event.message,
            event.details,
        );
    }
}

/// Record what a committed pass decided: why each new replica went where
/// it did, and which replicas a drain's move stopped (#659).
pub(crate) async fn record_pass_events(
    provenance: BTreeMap<crate::meat::types::AppId, crate::bun::decisions::Decision>,
    drain_moves: BTreeMap<crate::meat::types::AppId, DrainMoved>,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    record_placement_events(provenance_events(provenance), events).await;
    record_placement_events(drain_move_events(drain_moves), events).await;
}

/// Record `placement` events on this node.
async fn record_placement_events(
    placement: Vec<PlacementEvent>,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    let Some(events) = events else {
        return;
    };
    if placement.is_empty() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let mut store = events.write().await;
    for event in placement {
        store.record_with_details(
            now,
            crate::bun::events::EventKind::Placement,
            event.severity,
            Some(event.app_id.name.clone()),
            Some(event.app_id.namespace.clone()),
            None,
            event.message,
            event.details,
        );
    }
}

/// What changed in the cordon record since this leader last looked, and
/// remember what it holds now (#2106). The first look after gaining
/// leadership only seeds `seen`: the previous leader already recorded how
/// the record got there. A mark set and cleared between two ticks leaves
/// no change behind.
pub(crate) fn cordon_changes_since(
    seen: &mut Option<crate::cluster::cordon::Cordons>,
    now: &crate::cluster::cordon::Cordons,
) -> Vec<crate::cluster::cordon::CordonChange> {
    let changes = match seen.as_ref() {
        Some(before) if before != now => now.changes_since(before),
        _ => Vec::new(),
    };
    if seen.as_ref() != Some(now) {
        *seen = Some(now.clone());
    }
    changes
}

/// The timeline's words for one change to the cordon record, and its
/// machine-readable facts.
fn cordon_event(
    change: &crate::cluster::cordon::CordonChange,
) -> (String, BTreeMap<String, String>) {
    let (what, _) = change.reason.describe();
    let message = if change.set {
        format!(
            "{} cordoned by {what} (set by {}): it takes no new work",
            change.node, change.set_by
        )
    } else if change.still_cordoned {
        format!(
            "{}: {what}'s cordon cleared (set by {}); still cordoned for another reason",
            change.node, change.set_by
        )
    } else {
        format!(
            "{} uncordoned: {what}'s cordon cleared (set by {}), the last it held",
            change.node, change.set_by
        )
    };
    let details = BTreeMap::from([
        ("reason".to_string(), change.reason.to_string()),
        ("set_by".to_string(), change.set_by.clone()),
        (
            "change".to_string(),
            if change.set { "set" } else { "cleared" }.to_string(),
        ),
        (
            "still_cordoned".to_string(),
            change.still_cordoned.to_string(),
        ),
    ]);
    (message, details)
}

/// Record one `cordon` event per change on this node, for `relish timeline`.
pub(crate) async fn record_cordon_events(
    changes: &[crate::cluster::cordon::CordonChange],
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    let Some(events) = events else {
        return;
    };
    if changes.is_empty() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let mut store = events.write().await;
    for change in changes {
        let (message, details) = cordon_event(change);
        store.record_with_details(
            now,
            crate::bun::events::EventKind::Cordon,
            crate::bun::events::EventSeverity::Info,
            None,
            None,
            Some(change.node.clone()),
            message,
            details,
        );
    }
}

/// How many nodes a decision's `cordoned` evidence names before it counts
/// the rest.
const CORDONED_LISTED: usize = 4;

/// The cordoned nodes that could otherwise have run a workload with
/// `requirements`, each with every reason it's cordoned for, as a placement
/// decision's `cordoned` evidence: `n1 (drain), n2 (operator, upgrade)`.
/// Empty when no cordon changed what the scheduler could choose.
fn cordoned_evidence(
    cache: &ClusterStateCache,
    cordons: &crate::cluster::cordon::Cordons,
    requirements: &crate::meat::filter::WorkloadRequirements,
) -> String {
    let mut held_back: Vec<&str> = cache
        .nodes()
        .filter(|node| node.cordoned && cordons.is_cordoned(&node.node_id.0))
        .filter(|node| {
            // The same node, were it not cordoned. A reason that moves work
            // also made it not ready (`apply_cordons`), so that is undone
            // too; the cache no longer says whether it was ready before, so
            // a draining node that's also unwell is named all the same.
            let mut open = (*node).clone();
            open.cordoned = false;
            if cordons.moves_work(&node.node_id.0) {
                open.ready = true;
            }
            crate::meat::filter::passes_filter(requirements, &open, None)
        })
        .map(|node| node.node_id.0.as_str())
        .collect();
    held_back.sort_unstable();
    let more = held_back.len().saturating_sub(CORDONED_LISTED);
    let named: Vec<String> = held_back
        .iter()
        .take(CORDONED_LISTED)
        .map(|node| {
            let reasons: Vec<String> = cordons
                .of_node(node)
                .iter()
                .map(|cordon| cordon.reason.to_string())
                .collect();
            format!("{node} ({})", reasons.join(", "))
        })
        .collect();
    if more == 0 {
        named.join(", ")
    } else {
        format!("{} and {more} more", named.join(", "))
    }
}

/// `placement` as a decision's evidence names it: `default__web-0 on n1`.
fn instance_on_node(
    app_id: &crate::meat::types::AppId,
    placement: &crate::meat::types::Placement,
) -> String {
    let instance =
        crate::grill::InstanceIdentity::new(&app_id.namespace, &app_id.name, placement.ordinal)
            .instance_id()
            .0;
    format!("{instance} on {}", placement.node_id)
}

/// `placements` as [`instance_on_node`] names each, comma-separated.
fn instances_on_nodes(
    app_id: &crate::meat::types::AppId,
    placements: &[&crate::meat::types::Placement],
) -> String {
    placements
        .iter()
        .map(|placement| instance_on_node(app_id, placement))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The replicas of one app a pass stops because a drain has finished
/// moving them off their node (#659).
#[derive(Debug, Clone)]
pub struct DrainMoved {
    /// The `placement.drain_moved` decision, whose evidence is clipped
    /// like any decision's.
    decision: crate::bun::decisions::Decision,
    /// Every replica stopped, by its instance name. The event's sentence
    /// is written from these, not from the clipped evidence.
    stopped: Vec<String>,
    /// The draining nodes they were on.
    nodes: Vec<String>,
}

impl DrainMoved {
    /// The decision's `details`, as the event carries them.
    pub fn into_details(self) -> BTreeMap<String, String> {
        self.decision.into_details()
    }

    /// The event's sentence about `app_id`. It names every replica up to
    /// [`NAMES_LISTED`](crate::cluster::drain_events::NAMES_LISTED); past
    /// that it says how many stopped and names the first of them.
    fn message(&self, app_id: &crate::meat::types::AppId) -> String {
        use crate::cluster::drain_events::{NAMES_LISTED, capped};
        let stopped = if self.stopped.len() > NAMES_LISTED {
            format!(
                "{} replicas there ({})",
                self.stopped.len(),
                capped(self.stopped.clone()).join(", ")
            )
        } else {
            format!("{} there", self.stopped.join(", "))
        };
        format!(
            "moved {app_id} off {}, which {} draining: stopped {stopped}, which the app can \
             spare",
            self.nodes.join(" and "),
            if self.nodes.len() == 1 { "is" } else { "are" },
        )
    }
}

/// The decision that stops the replicas of `app_id` a drain has finished
/// moving off their node (#659): those of `leaving` this pass doesn't keep
/// in `retained`. `None` when it stops none, or when the app wants no
/// replicas at all, which is a stop, not a move.
// TODO(#3194): a replica dropped for a scale-in in the same pass is recorded
// as moved too; the committed state can't tell the two apart.
fn drain_move_provenance(
    app_id: &crate::meat::types::AppId,
    want: usize,
    leaving: &[crate::meat::types::Placement],
    retained: &[crate::meat::types::Placement],
) -> Option<DrainMoved> {
    if want == 0 {
        return None;
    }
    let stopped: Vec<&crate::meat::types::Placement> = leaving
        .iter()
        .filter(|placement| {
            !retained
                .iter()
                .any(|kept| kept.ordinal == placement.ordinal)
        })
        .collect();
    if stopped.is_empty() {
        return None;
    }
    let draining: std::collections::BTreeSet<&str> = stopped
        .iter()
        .map(|placement| placement.node_id.0.as_str())
        .collect();
    let nodes: Vec<String> = draining.into_iter().map(str::to_string).collect();
    let mut decision = crate::bun::decisions::Decision::new("placement.drain_moved")
        .with("stopped", instances_on_nodes(app_id, &stopped))
        .with("draining", nodes.join(", "))
        .with("wanted", want);
    if !retained.is_empty() {
        let still: Vec<&crate::meat::types::Placement> = retained.iter().collect();
        decision = decision.with("still_leaving", instances_on_nodes(app_id, &still));
    }
    Some(DrainMoved {
        decision,
        stopped: stopped
            .iter()
            .map(|placement| crate::cluster::drain_events::instance(app_id, placement.ordinal))
            .collect(),
        nodes,
    })
}

/// The events for the replicas committed decisions stopped because a drain
/// moved them, in the timeline's words.
fn drain_move_events(
    moves: BTreeMap<crate::meat::types::AppId, DrainMoved>,
) -> Vec<PlacementEvent> {
    moves
        .into_iter()
        .map(|(app_id, moved)| PlacementEvent {
            message: moved.message(&app_id),
            app_id,
            severity: crate::bun::events::EventSeverity::Info,
            details: moved.into_details(),
        })
        .collect()
}

/// The time in Unix seconds.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// What the leader's loop reads to judge whether a draining node has
/// emptied, beyond its state reports: which members have gone for good, and
/// which job chunks each node still runs.
///
/// `bun` builds both for its API after it has spawned the scheduling loop,
/// so the loop takes this handle empty and `bun` fills it once
/// ([`DrainView::set`]). Until then the loop can't vouch for a node's job
/// chunks, and a draining node that is still a member isn't called drained.
#[derive(Clone, Default)]
pub struct DrainView(Arc<std::sync::OnceLock<DrainViewParts>>);

struct DrainViewParts {
    known: crate::bun::api::KnownMembers,
    task_arrays: Option<Arc<crate::bun::task_array_leader::TaskArrayService>>,
}

impl std::fmt::Debug for DrainView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrainView")
            .field("set", &self.0.get().is_some())
            .finish()
    }
}

impl DrainView {
    /// Give the loop the API's view of the members and the node's
    /// task-array service. `task_arrays` is `None` only on a node built
    /// with no task-array service at all, where no node runs job chunks.
    /// Setting it a second time changes nothing.
    pub fn set(
        &self,
        known: crate::bun::api::KnownMembers,
        task_arrays: Option<Arc<crate::bun::task_array_leader::TaskArrayService>>,
    ) {
        let _ = self.0.set(DrainViewParts { known, task_arrays });
    }

    /// The live members whose labels this node hasn't heard, each with how
    /// many seconds ago it learned they're in the cluster
    /// ([`KnownMembers::labels_unheard_secs`](crate::bun::api::KnownMembers::labels_unheard_secs)).
    /// Empty until the view is set.
    async fn labels_unheard_secs(&self) -> HashMap<NodeId, u64> {
        match self.0.get() {
            Some(parts) => {
                let now = std::time::Instant::now();
                parts.known.labels_unheard_secs(now).await
            }
            None => HashMap::new(),
        }
    }

    /// What `node` itself last said it runs, built by the same
    /// [`crate::cluster::drain::node_activity`] the drain's API route uses,
    /// so the timeline and `relish drain status` can't disagree about when
    /// a node is drained. `live` is the members this loop's gossip watch
    /// lists as alive or suspect, which decides presence until the view is
    /// set. `term` is the council's current term, which the task-array
    /// service needs to vouch for its chunk counts.
    async fn activity(
        &self,
        desired: &crate::council::types::DesiredState,
        reports: &AggregatedState,
        live: &HashSet<NodeId>,
        node: &NodeId,
        term: u64,
    ) -> Option<crate::cluster::drain::NodeActivity> {
        use crate::cluster::drain::NodePresence;
        let (presence, job_chunks) = match self.0.get() {
            Some(parts) => {
                let presence = parts.known.presence(desired, node).await;
                let job_chunks = match &parts.task_arrays {
                    Some(task_arrays) => task_arrays.live_chunks_on(node, term).await,
                    None => Some(BTreeMap::new()),
                };
                (presence, job_chunks)
            }
            None if live.contains(node) => (NodePresence::Present, None),
            None => (NodePresence::Gone, None),
        };
        crate::cluster::drain::node_activity(reports, node, job_chunks, presence)
    }
}

/// Every drain's status as this leader sees it now, by node (#659), given
/// what each draining node last said it runs (`None`: the leader can't say
/// yet).
fn drain_statuses(
    desired: &crate::council::types::DesiredState,
    activities: &BTreeMap<String, Option<crate::cluster::drain::NodeActivity>>,
    now_unix_secs: u64,
) -> BTreeMap<String, crate::cluster::drain::DrainStatus> {
    desired
        .drains
        .keys()
        .filter_map(|node| {
            // A node the caller didn't ask about is one it can't vouch for.
            let activity = activities.get(node).cloned().flatten();
            let status = crate::cluster::drain::status(desired, node, now_unix_secs, activity)?;
            Some((node.clone(), status))
        })
        .collect()
}

/// A last look at each drain `observer` remembers whose record has gone:
/// how it would stand now if it were still on, from what its node says it
/// runs now. An operator can uncordon a node the moment `relish drain
/// status` calls it drained, up to a tick before this loop would have seen
/// that, and the status from the tick before would then describe work that
/// has since stopped. Empty, and free, on every tick no drain ends.
fn ended_drain_statuses(
    observer: &crate::cluster::drain_events::DrainObserver,
    desired: &crate::council::types::DesiredState,
    activities: &BTreeMap<String, Option<crate::cluster::drain::NodeActivity>>,
    now_unix_secs: u64,
) -> BTreeMap<String, crate::cluster::drain::DrainStatus> {
    let gone: Vec<(&String, &crate::cluster::drain::DrainStatus)> = observer
        .remembered()
        .filter(|(node, _)| !desired.drains.contains_key(*node))
        .collect();
    if gone.is_empty() {
        return BTreeMap::new();
    }
    // The state with each ended drain's record put back, as the observer
    // last saw it, so `drain::status` judges it by the one set of rules.
    let mut as_it_was = desired.clone();
    for (node, last) in &gone {
        as_it_was.drains.insert(
            (*node).clone(),
            crate::cluster::drain::DrainRecord {
                set_by: last.set_by.clone(),
                owner: last.owner.clone(),
                started_at_unix_secs: last.started_at_unix_secs,
                timeout_secs: last
                    .deadline_unix_secs
                    .saturating_sub(last.started_at_unix_secs),
                force: last.force,
                forced_stops: last.stopped.clone(),
                move_volumes: last.move_volumes,
            },
        );
    }
    drain_statuses(&as_it_was, activities, now_unix_secs)
        .into_iter()
        .filter(|(node, _)| !desired.drains.contains_key(node))
        .collect()
}

/// Record on this node what changed in the cluster's drains since
/// `observer` last looked, for `relish timeline` (#659). The leader's loop
/// calls it every tick; `activities` is what each draining node last said
/// it runs ([`DrainView::activity`]) and `now` the time in Unix seconds.
pub(crate) async fn record_drain_changes(
    observer: &mut crate::cluster::drain_events::DrainObserver,
    desired: &crate::council::types::DesiredState,
    activities: &BTreeMap<String, Option<crate::cluster::drain::NodeActivity>>,
    now: u64,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    let statuses = drain_statuses(desired, activities, now);
    let ended = ended_drain_statuses(observer, desired, activities, now);
    let changes = observer.observe_with_ends(&statuses, &ended, now);
    let Some(events) = events else {
        return;
    };
    if changes.is_empty() {
        return;
    }
    let mut store = events.write().await;
    for change in changes {
        store.record_with_details(
            now,
            change.kind,
            change.severity,
            change.app.as_ref().map(|app| app.name.clone()),
            change.app.as_ref().map(|app| app.namespace.clone()),
            Some(change.node),
            change.message,
            change.details,
        );
    }
}

/// Put `changes` in this node's events ring at `now`.
async fn record_move_events(
    changes: Vec<crate::cluster::move_events::MoveEvent>,
    now: u64,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    let Some(events) = events else {
        return;
    };
    if changes.is_empty() {
        return;
    }
    let mut store = events.write().await;
    for change in changes {
        store.record_with_details(
            now,
            change.kind,
            change.severity,
            Some(change.app.name),
            Some(change.app.namespace),
            Some(change.node),
            change.message,
            change.details,
        );
    }
}

/// Record on this node what changed in the cluster's moves since
/// `observer` last looked, for `relish timeline` (#659). The leader's loop
/// calls it every tick, before [`record_drain_changes`]; `now` is the time
/// in Unix seconds.
pub(crate) async fn record_move_changes(
    observer: &mut crate::cluster::move_events::MoveObserver,
    moves: &crate::moves::Moves,
    now: u64,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    let changes = observer.observe(moves);
    record_move_events(changes, now, events).await;
}

/// Record what the leader decided this tick about the cold moves of its
/// drains (#659): each target it chose, once the council took the request
/// (`moves` is the council's record read after it, which has the move's
/// id), and each replica in `no_target` that newly has no node to go to.
pub(crate) async fn record_move_decisions(
    observer: &mut crate::cluster::move_events::MoveObserver,
    targets_chosen: &[crate::cluster::drain::TargetChoice],
    no_target: &[crate::cluster::drain::ColdMoveWait],
    moves: &crate::moves::Moves,
    now: u64,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    let mut changes: Vec<_> = targets_chosen
        .iter()
        .map(|choice| {
            let id = moves
                .latest_for(&choice.replica)
                .filter(|record| record.target == choice.target)
                .map(|record| record.id);
            crate::cluster::move_events::target_chosen_event(choice, id)
        })
        .collect();
    changes.extend(observer.observe_waiting(no_target));
    record_move_events(changes, now, events).await;
}

/// Alive members whose reports went stale more than `grace` ago (D28).
///
/// A node can stay alive in gossip while its report worker is wedged. Its
/// replicas may still be serving, so for `grace` they hold: moving them
/// would duplicate a replica just because its reporter stalled (#423).
/// After that, availability wins and they move. A node this leader has never
/// heard from is measured from when the leader started listening, so a new
/// leader gives every node the full grace.
fn lapsed_nodes(
    alive: &HashSet<NodeId>,
    reports: &AggregatedState,
    grace: Duration,
) -> HashSet<NodeId> {
    let now = tokio::time::Instant::now();
    alive
        .iter()
        .filter(|node| reports.stale_nodes.contains(*node))
        .filter(|node| {
            // A stale node with no recorded time holds: no evidence of how
            // long, so no move.
            reports
                .stale_since
                .get(*node)
                .is_some_and(|since| now.saturating_duration_since(*since) >= grace)
        })
        .cloned()
        .collect()
}

/// Plan a pass with the cluster's configured DNS requirement.
///
/// For every desired app whose current placements are missing, wrongly
/// sized, or on a now-ineligible node, this runs the scheduler and records
/// the decision. Each committed decision reserves its resources in `cache`
/// before the next app plans, so apps in the same pass reserve against each
/// other (the CP8 double-booking fix). Daemon apps converge against the
/// currently eligible nodes: they gain an instance as a node becomes
/// eligible and lose one as a node leaves or is cordoned, because the
/// scheduler re-plans a daemon set over the live filtered node list each
/// tick. `quotas` gates admission cumulatively per namespace.
///
/// The DNS requirement is an explicit configuration input. Deriving it from
/// live capability reports creates a fail-open edge: if every DNS lease
/// expires, absence would look exactly like an intentionally disabled
/// resolver.
pub fn plan_pass(
    cache: &mut ClusterStateCache,
    desired: &crate::council::types::DesiredState,
    members: &PassMembers,
    quotas: &mut crate::meat::quota::QuotaLedger,
    dns_required: bool,
) -> PassPlan {
    use crate::meat::scheduler::{Placed, Scheduler};

    let PassMembers {
        alive,
        suspect,
        unheard,
        lapsed,
    } = members;

    crate::meat::admission::reserve_commitments(cache, desired);
    cache.set_preferred_targets(
        desired
            .os_rollout
            .as_ref()
            .map(crate::os::rollout::OsRollout::updated_nodes)
            .unwrap_or_default()
            .into_iter()
            .map(NodeId::new)
            .collect(),
    );

    for node_id in cache.node_ids() {
        if desired
            .security_state
            .crl
            .retired_nodes
            .contains_key(&node_id.0)
            && let Some(mut node) = cache.get_node(&node_id).cloned()
        {
            node.ready = false;
            cache.set_node(node);
        }
    }
    let retired: HashSet<NodeId> = desired
        .security_state
        .crl
        .retired_nodes
        .keys()
        .map(NodeId::new)
        .collect();
    let os_rollout_cordoned: HashSet<NodeId> = desired
        .cordons
        .holding(crate::cluster::cordon::CordonReason::OsRollout)
        .map(NodeId::new)
        .collect();
    let drained: HashSet<NodeId> = desired.drains.keys().map(NodeId::new).collect();
    let forced: HashSet<(crate::meat::types::AppId, u32)> = desired
        .drains
        .values()
        .flat_map(|record| &record.forced_stops)
        .map(|stop| (stop.app.clone(), stop.ordinal))
        .collect();
    let liveness = Liveness {
        alive,
        suspect,
        unheard,
        lapsed,
        retired: &retired,
        os_rollout_cordoned: &os_rollout_cordoned,
        drained: &drained,
        forced: &forced,
        dns_required,
    };
    let mut decisions = Vec::new();
    let mut quota_blocked = BTreeMap::new();
    let mut unschedulable = BTreeMap::new();
    let mut provenance = BTreeMap::new();
    let mut drain_moves = BTreeMap::new();
    let mut cordoned_out = BTreeMap::new();
    let mut home_problems = super::home_problem::Judged::new();
    // What this pass will commit, held under the council's admission limits
    // (#2366). The pass is one Raft entry, refused whole when it's over
    // either; since every pass plans from committed state, the same
    // oversized pass would be refused every tick and nothing would place.
    let mut placements_in_pass = 0usize;
    let mut deferred = 0usize;
    // A stable order so a pass is deterministic (HashMap iteration isn't).
    let mut app_ids: Vec<_> = desired.apps.keys().cloned().collect();
    app_ids.sort_by_key(|a| a.to_string());
    let overrides = autoscale_overrides(desired);

    // Precompute each app's target replica count and whether it is already
    // converged, up front. A placement is only OK if it targets a node still
    // alive, ready and capable of enforcing the spec — capability loss is a
    // state change that forces the same re-plan as node loss or a cordon.
    let port_sharers = committed_host_ports(desired);
    let mut planned: Vec<AppPass<'_>> = Vec::with_capacity(app_ids.len());
    for app_id in &app_ids {
        let Some(spec) = desired.apps.get(app_id) else {
            continue;
        };
        // `relish stop` pins an app at zero until it is applied again.
        let override_replicas = if desired.stopped_apps.contains(app_id) {
            Some(0)
        } else {
            overrides.get(app_id.to_string().as_str()).copied()
        };
        // A daemon set targets every *eligible* node, so its convergence count
        // is the eligible-node count, not every alive node (M25), plus the
        // copies it keeps on nodes that can't be judged right now: a stale
        // node within its grace, a suspect or an unheard one (D28).
        let mut held_daemons = Vec::new();
        let want = if override_replicas.is_none() && matches!(spec.replicas, Replicas::DaemonSet) {
            let eligible: HashSet<NodeId> = crate::meat::scheduler::daemon_candidates(
                cache,
                app_id,
                &committed_footprints(desired, app_id),
                &crate::meat::filter::WorkloadRequirements::for_app(spec, dns_required),
            )
            .into_iter()
            .collect();
            held_daemons = desired
                .scheduling
                .get(app_id)
                .into_iter()
                .flatten()
                .filter(|p| {
                    !eligible.contains(&p.node_id) && liveness.keeps(app_id, p, spec, cache)
                })
                .cloned()
                .collect();
            eligible.len() + held_daemons.len()
        } else {
            // A replica a forced drain stopped isn't started again
            // anywhere until the drain ends (#656).
            let replicas = effective_replicas(spec, override_replicas, alive.len());
            replicas - crate::cluster::drain::held_stop_count(desired, app_id, replicas)
        };
        let requested = scheduler_resources(spec);
        let converged = desired
            .scheduling
            .get(app_id)
            .map(|placements| {
                placements.len() == want
                    && placements
                        .iter()
                        .all(|p| p.resources == requested && liveness.keeps(app_id, p, spec, cache))
                    && host_port_collisions(app_id, spec, placements, &port_sharers, cache)
                        .is_empty()
            })
            .unwrap_or(false);
        planned.push(AppPass {
            app_id,
            spec,
            override_replicas,
            want,
            converged,
            held_daemons,
        });
    }

    // Seed the quota ledger with every app's committed placements BEFORE
    // admitting anything, at the footprint each was committed with: that is
    // what runs. Converged or not makes no difference. An app the quota
    // refuses a scale-up, or one that lost a node, still runs what it has, and
    // leaving it out let the next app in its namespace take that room (#2462).
    if !quotas.is_empty() {
        for app in &planned {
            if let Some(placements) = desired.scheduling.get(app.app_id) {
                quotas.charge_committed_placements(
                    &app.app_id.namespace,
                    placements.iter().map(|placement| &placement.resources),
                );
            }
        }
    }

    for AppPass {
        app_id,
        spec,
        override_replicas,
        want,
        converged,
        held_daemons,
    } in planned
    {
        // A stopped app starts nowhere, so its homes aren't judged; an app
        // without a volume has none.
        let judged = has_managed_volume(spec) && !desired.stopped_apps.contains(app_id);
        let gone = if judged {
            homes_gone(desired, app_id, spec, alive, suspect)
        } else {
            HomeProblems::new()
        };
        if converged {
            if judged {
                home_problems.insert(app_id.clone(), HomeProblem::first_of(&gone));
            }
            continue;
        }

        // A full pass leaves the rest to the next one. A decision holds at
        // most `want` placements, so checking before planning keeps the pass
        // under both limits without planning what it can't commit. Apps go
        // in name order and the committed ones converge, so the next pass
        // starts where this one stopped. An app too big to share a pass
        // goes alone: the council admits a single decision of any size.
        if decisions.len() >= crate::meat::types::MAX_PASS_DECISIONS
            || (!decisions.is_empty()
                && placements_in_pass.saturating_add(want)
                    > crate::meat::types::MAX_PASS_PLACEMENTS)
        {
            deferred += 1;
            // Keep what the council already says about it, so a deferred app
            // neither loses its recorded reason nor writes a new one.
            if let Some(reason) = desired.quota_blocked.get(app_id) {
                quota_blocked.insert(app_id.clone(), reason.clone());
            }
            if let Some(short) = desired.unschedulable.get(app_id) {
                unschedulable.insert(app_id.clone(), *short);
            }
            continue;
        }

        // Quota admission (cumulative within the pass, on top of the seeded
        // committed usage): only what the app adds to what it already runs.
        // A rejection is returned with the plan, and the leader records it in
        // council state, so the app isn't left pending without an
        // explanation anyone can read.
        let per_replica = scheduler_resources(spec);
        let committed = desired.scheduling.get(app_id);
        if !quotas.is_empty()
            && let Err(e) = admit_growth(quotas, app_id, &per_replica, want, committed)
        {
            // Log only news, not the same rejection every tick.
            if desired.quota_blocked.get(app_id) != Some(&e) {
                crate::diag!("scheduler: quota rejects {app_id}: {e}");
            }
            quota_blocked.insert(app_id.clone(), e);
            // Nothing starts, but what's wrong with its homes is still true,
            // and it waits for them once the quota has room.
            if judged && !matches!(spec.replicas, Replicas::DaemonSet) {
                let placed = committed.map_or(0, Vec::len);
                let home = VolumeHome {
                    cache,
                    alive,
                    suspect,
                    unheard,
                    dns_required,
                };
                let homes = awaited_homes(desired, app_id, spec);
                let mut problems = gone;
                if let HomeOutcome::Wait(waits) =
                    home.judge(spec, &homes, want.saturating_sub(placed))
                {
                    problems.extend(waits);
                }
                home_problems.insert(app_id.clone(), HomeProblem::first_of(&problems));
            } else if judged {
                home_problems.insert(app_id.clone(), HomeProblem::first_of(&gone));
            }
            continue;
        }

        // Feed the scheduler the effective replica count. The scheduler
        // reserves into the SHARED cache, so the next app sees this app's
        // footprint.
        let mut effective_spec = spec.clone();
        if let Some(n) = override_replicas {
            effective_spec.replicas = Replicas::Fixed(n);
        }
        // A fixed-size app keeps the placements that still hold and only
        // places the rest. Losing one node of three must not move the
        // replicas on the other two: they're serving, and replacing them
        // would restart them for nothing. A scale-down keeps the lowest
        // ordinals, so it retires the highest. A daemon set keeps its
        // copies on nodes it can't judge yet, and is re-placed on the rest.
        // A replica a move holds stays where the move has it, whatever its
        // node's state: only the move hands it on (#657).
        let previous = desired
            .scheduling
            .get(app_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // A replica that can't hold its host port where it is (a spec
        // change put it there beside another holder) never starts there, so
        // it neither stays nor waits there (#2611). Moving it never leaves
        // data behind: a host app can't have a managed volume, since
        // validation refuses volumes on `exec` and `script` apps (#701).
        let collided = host_port_collisions(app_id, spec, previous, &port_sharers, cache);
        // A drain surges a moving app's replicas off the node (#656): each
        // keeps running while its replacement starts elsewhere.
        let leaving: Vec<crate::meat::types::Placement> = match effective_spec.replicas {
            Replicas::Fixed(_) if crate::cluster::drain::surges(spec) => {
                // A drained node that has died or lapsed loses its replicas
                // the way any such node does: they're replaced, not waited for.
                // One a forced drain stopped, because no other node could
                // take it, isn't leaving for anywhere: it stops now (#3227).
                previous
                    .iter()
                    .filter(|p| drained.contains(&p.node_id) && !collided.contains(&p.ordinal))
                    .filter(|p| !liveness.lost(&p.node_id))
                    .filter(|p| !liveness.forced.contains(&(app_id.clone(), p.ordinal)))
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        };
        let mut kept: Vec<crate::meat::types::Placement> = match effective_spec.replicas {
            Replicas::Fixed(_) => {
                let mut holding: Vec<_> = previous
                    .iter()
                    .filter(|p| !collided.contains(&p.ordinal))
                    .filter(|p| {
                        // A replica a move holds stays where the move has it,
                        // whatever a drain or its node's state says (#657);
                        // the drain waits for the move to end.
                        let held = desired.moves.holds(&crate::moves::Replica {
                            app: app_id.clone(),
                            ordinal: p.ordinal,
                        });
                        held || (!leaving.iter().any(|l| l.ordinal == p.ordinal)
                            && liveness.keeps(app_id, p, spec, cache))
                    })
                    .cloned()
                    .collect();
                // The rule for every fixed-replica app with more than it
                // wants (a scale-down, or an uncordon part-way through a
                // drain's surge): keep the serving replicas first, then
                // the lowest ordinals. A surge's replacement may hold a
                // lower ordinal than the old replica it hasn't yet taken
                // over from (the review of #3090), and a scale-down
                // shouldn't retire a healthy replica to keep a failing one.
                holding
                    .sort_by_key(|p| (!cache.is_serving(&p.node_id, app_id, p.ordinal), p.ordinal));
                holding.truncate(want);
                holding.sort_by_key(|p| p.ordinal);
                holding
            }
            Replicas::DaemonSet => held_daemons,
        };
        // A kept replica whose request changed is resized where it runs:
        // its node trades the footprint it was committed with for the new
        // one, and the decision records the new one.
        for placement in &mut kept {
            if placement.resources != per_replica {
                cache.release(&placement.node_id, app_id, &placement.resources);
                cache.reserve(&placement.node_id, app_id, &per_replica);
                placement.resources = per_replica;
            }
        }
        if judged {
            home_problems.insert(app_id.clone(), HomeProblem::first_of(&gone));
        }
        let mut from_home: Vec<crate::meat::types::Placement> = Vec::new();
        if let Replicas::Fixed(_) = effective_spec.replicas {
            // A replica with no placement left (the app was stopped, or a
            // forced drain stopped this one and has ended) goes back to the
            // node that holds its managed volumes.
            if kept.len() < want {
                let home = VolumeHome {
                    cache,
                    alive,
                    suspect,
                    unheard,
                    dns_required,
                };
                match home.reserve(
                    app_id,
                    spec,
                    &awaited_homes(desired, app_id, spec),
                    want - kept.len(),
                ) {
                    HomeOutcome::Placed(placements) => {
                        from_home = placements.clone();
                        kept.extend(placements);
                    }
                    HomeOutcome::Wait(waits) => {
                        let mut problems = gone;
                        problems.extend(waits);
                        home_problems.insert(app_id.clone(), HomeProblem::first_of(&problems));
                        continue;
                    }
                }
            }
            effective_spec.replicas = Replicas::Fixed((want - kept.len()) as u32);
            // Spread the rest against what's kept, not against what the
            // nodes last reported: a report can lag a new leader, or still
            // list a replica on its way out.
            count_kept_replicas(cache, app_id, &kept);
        }
        // The scheduler owns its cache, so hand it the shared one and take
        // it back afterwards (Rust move semantics — no shared &mut alias).
        // Every replica it placed stays reserved, even when some found no
        // node: those run, and later apps in the pass must see them (D29).
        let cordoned = cordoned_evidence(
            cache,
            &desired.cordons,
            &crate::meat::filter::WorkloadRequirements::for_app(spec, dns_required),
        );
        let mut scheduler = Scheduler::new(std::mem::take(cache))
            .with_dns_required(dns_required)
            .with_daemon_credit(committed_footprints(desired, app_id));
        let Placed {
            mut decision,
            mut unplaced,
            mut choices,
        } = scheduler.place_app(app_id, &effective_spec);
        // The yield pass (#1967). Free room comes first, but an app isn't
        // left unplaced for room only job work holds: counting that room as
        // free, the scheduler places the rest on the node with the most room
        // after apps. Its job work yields the room at the next task
        // boundary; nothing running is stopped. A node that refused this
        // app outright has no room to make, so it sits the pass out.
        let mut yielded = 0;
        if let Some(short) =
            unplaced.filter(|short| short.reason == crate::meat::types::UnplacedReason::NoRoom)
            && matches!(effective_spec.replicas, Replicas::Fixed(_))
        {
            let credited = scheduler.cluster.credit_job_reservations();
            if !credited.is_empty() {
                let refusing = scheduler.cluster.sit_out_refusing_nodes(app_id);
                let mut rest = effective_spec.clone();
                rest.replicas = Replicas::Fixed(short.missing);
                let more = scheduler.place_app(app_id, &rest);
                scheduler.cluster.restore_readiness(refusing);
                yielded = more.decision.placements.len();
                decision.placements.extend(more.decision.placements);
                choices.extend(more.choices);
                unplaced = more.unplaced;
            }
            scheduler.cluster.restore_job_reservations(credited);
        }
        *cache = scheduler.cluster;
        let retained = retained_leaving(
            app_id,
            spec,
            desired.rollouts.get(app_id),
            want,
            &leaving,
            &kept,
            decision.placements.len(),
            cache,
        );
        if let Some(unplaced) = unplaced {
            if !cordoned.is_empty() {
                cordoned_out.insert(app_id.clone(), cordoned.clone());
            }
            unschedulable.insert(
                app_id.clone(),
                crate::meat::types::Unschedulable {
                    placed: u32::try_from(kept.len() + decision.placements.len())
                        .unwrap_or(u32::MAX),
                    wanted: u32::try_from(want).unwrap_or(u32::MAX),
                    reason: unplaced.reason,
                },
            );
            // A replica that no longer holds but has nowhere else to go
            // stays committed where it was: dropping it would retire a
            // workload that may still run, and replace it with nothing. It
            // moves once a node can take it.
            let mut stranded: Vec<_> = previous
                .iter()
                .filter(|p| !kept.iter().any(|k| k.ordinal == p.ordinal))
                .filter(|p| !collided.contains(&p.ordinal))
                .filter(|p| !leaving.iter().any(|l| l.ordinal == p.ordinal))
                .filter(|p| !liveness.forced.contains(&(app_id.clone(), p.ordinal)))
                .cloned()
                .collect();
            stranded.sort_by_key(|p| p.ordinal);
            stranded.truncate(unplaced.missing as usize);
            kept.extend(stranded);
        }
        let drain_move = drain_move_provenance(app_id, want, &leaving, &retained);
        kept.extend(retained);
        let kept_count = kept.len() - from_home.len().min(kept.len());
        let added_nodes: Vec<NodeId> = decision
            .placements
            .iter()
            .map(|p| p.node_id.clone())
            .collect();
        // A replica a forced drain holds stopped keeps its ordinal while
        // the drain lasts (#3227).
        let stopped_ordinals: HashSet<u32> = liveness
            .forced
            .iter()
            .filter(|(app, _)| app == app_id)
            .map(|(_, ordinal)| *ordinal)
            .collect();
        let (placements, added_ordinals) =
            number_placements(previous, kept, decision.placements, &stopped_ordinals);
        // A short app plans the same placements tick after tick; committing
        // them again would only grow the Raft log.
        if !same_placements(previous, &placements) {
            let added: Vec<(u32, NodeId)> = added_ordinals.into_iter().zip(added_nodes).collect();
            let why = PlacementWhy {
                app_id,
                daemon: matches!(effective_spec.replicas, Replicas::DaemonSet),
                want,
                kept: kept_count,
                home: &from_home,
                added: &added,
                choices: &choices,
                yielded,
                leaving: &leaving,
                cordoned: &cordoned,
            };
            if let Some(decision) = placement_provenance(&why) {
                provenance.insert(app_id.clone(), decision);
            }
            if let Some(decision) = drain_move {
                drain_moves.insert(app_id.clone(), decision);
            }
            placements_in_pass = placements_in_pass.saturating_add(placements.len());
            decisions.push(crate::meat::types::SchedulingDecision {
                app_id: app_id.clone(),
                placements,
            });
        }
    }
    PassPlan {
        decisions,
        quota_blocked,
        unschedulable,
        provenance,
        drain_moves,
        cordoned_out,
        deferred,
        home_problems,
    }
}

/// The replicas a drain is moving off their node that keep running this
/// pass (#656): those with no replacement placed, those the app's
/// availability budget still needs, and those the leader hasn't committed
/// a step for (#3098). The budget is the app's replica count less its
/// deploy's `max_unavailable`, less what its rollout's steps spend of it;
/// [`crate::cluster::drain::stoppable`] holds the rule and its property
/// test.
#[allow(clippy::too_many_arguments)]
fn retained_leaving(
    app_id: &crate::meat::types::AppId,
    spec: &AppSpec,
    rollouts: Option<&crate::meat::deploy_types::AppRollouts>,
    want: usize,
    leaving: &[crate::meat::types::Placement],
    kept: &[crate::meat::types::Placement],
    added: usize,
    cache: &ClusterStateCache,
) -> Vec<crate::meat::types::Placement> {
    if leaving.is_empty() {
        return Vec::new();
    }
    let serving_staying = kept
        .iter()
        .filter(|p| cache.is_serving(&p.node_id, app_id, p.ordinal))
        .count();
    let must_keep = want.saturating_sub(kept.len().saturating_add(added));
    // A leaving replica serves unless its node's fresh report says it
    // doesn't. The cache holds only nodes with a fresh report, so a leader
    // that has just taken over, or whose report from the node is stale
    // within the grace, keeps the replica rather than stop one that may be
    // the app's only server (the review of #3090).
    let candidates: Vec<(crate::cluster::drain::Leaving, &str)> = leaving
        .iter()
        .map(|p| {
            let replica = crate::cluster::drain::Leaving {
                ordinal: p.ordinal,
                serving: cache.get_node(&p.node_id).is_none()
                    || cache.is_serving(&p.node_id, app_id, p.ordinal),
            };
            (replica, p.node_id.0.as_str())
        })
        .collect();
    let stops = crate::cluster::drain::stoppable(
        &candidates,
        rollouts,
        serving_staying,
        want,
        crate::cluster::drain::drain_budget(spec),
        must_keep,
    );
    leaving
        .iter()
        .filter(|p| !stops.contains(&p.ordinal))
        .cloned()
        .collect()
}

/// Admit to `quotas` what an app adds to its `committed` placements when it
/// runs `want` replicas of `per_replica`: the resources over what it was
/// committed with, and the replicas over how many it has. An app with no
/// committed entry is new and takes an app slot too. A scale-down, or a
/// replacement for a lost replica, adds nothing and is never refused.
fn admit_growth(
    quotas: &mut crate::meat::quota::QuotaLedger,
    app_id: &crate::meat::types::AppId,
    per_replica: &Resources,
    want: usize,
    committed: Option<&Vec<crate::meat::types::Placement>>,
) -> Result<(), crate::meat::quota::QuotaError> {
    let placements = committed.map(Vec::as_slice).unwrap_or_default();
    let running = placements
        .iter()
        .fold(Resources::default(), |sum, placement| {
            sum.saturating_add(&placement.resources)
        });
    let wanted = per_replica.saturating_mul(u32::try_from(want).unwrap_or(u32::MAX));
    let new_replicas = u32::try_from(want.saturating_sub(placements.len())).unwrap_or(u32::MAX);
    quotas.try_admit_growth(
        &app_id.namespace,
        &wanted.saturating_sub(&running),
        new_replicas,
        committed.is_none(),
    )
}

/// What one app's pass decided, for [`placement_provenance`].
struct PlacementWhy<'a> {
    app_id: &'a crate::meat::types::AppId,
    /// Whether it's a daemon set.
    daemon: bool,
    /// Replicas it wants.
    want: usize,
    /// Replicas that stayed where they were.
    kept: usize,
    /// Placements that went back to the nodes holding its volumes.
    home: &'a [crate::meat::types::Placement],
    /// The scheduler's new placements: final ordinal and node, in the
    /// scheduler's order.
    added: &'a [(u32, NodeId)],
    /// Why each of `added` went where it did, in the same order. Empty for
    /// a daemon set.
    choices: &'a [crate::meat::scheduler::ReplicaChoice],
    /// How many of `added` went on room job work holds (#1967).
    yielded: usize,
    /// The replicas a drain is moving off their node, which `added`
    /// replace (#659).
    leaving: &'a [crate::meat::types::Placement],
    /// The cordoned nodes and why, as [`cordoned_evidence`] words them.
    cordoned: &'a str,
}

/// The decision a committed placement records: the rule that placed the new
/// replicas and, per instance, the evidence. `None` when the pass placed
/// nothing new (a resize in place, or a short app keeping what it had).
fn placement_provenance(why: &PlacementWhy<'_>) -> Option<crate::bun::decisions::Decision> {
    use crate::bun::decisions::Decision;
    let instance = |ordinal: u32| {
        crate::grill::InstanceIdentity::new(&why.app_id.namespace, &why.app_id.name, ordinal)
            .instance_id()
            .0
    };
    if why.daemon {
        let mut decision = Decision::new("placement.daemon").with("eligible", why.added.len());
        if !why.cordoned.is_empty() {
            decision = decision.with("cordoned", why.cordoned);
        }
        for (ordinal, node) in why.added {
            decision = decision.with(instance(*ordinal), node);
        }
        return Some(decision);
    }
    if why.added.is_empty() && why.home.is_empty() {
        return None;
    }
    let mut decision = if why.added.is_empty() {
        Decision::new("placement.volume_home")
    } else if why.yielded > 0 {
        Decision::new("placement.jobs_yield_to_apps")
            .with("wanted", why.want)
            .with("kept", why.kept)
            .with("yielded", why.yielded)
    } else {
        Decision::new("placement.scored")
            .with("wanted", why.want)
            .with("kept", why.kept)
    };
    // Before the instances, so a big app's evidence limit drops those first.
    if !why.added.is_empty() {
        if !why.leaving.is_empty() {
            let leaving: Vec<&crate::meat::types::Placement> = why.leaving.iter().collect();
            decision = decision.with("leaving", instances_on_nodes(why.app_id, &leaving));
        }
        if !why.cordoned.is_empty() {
            decision = decision.with("cordoned", why.cordoned);
        }
    }
    for placement in why.home {
        decision = decision.with(
            instance(placement.ordinal),
            format!("{}: holds its volumes", placement.node_id),
        );
    }
    for ((ordinal, node), choice) in why.added.iter().zip(why.choices) {
        debug_assert_eq!(node, &choice.node);
        decision = decision.with(instance(*ordinal), choice);
    }
    Some(decision)
}

/// One app's place in a pass: what it wants, and whether it already has it.
struct AppPass<'a> {
    app_id: &'a crate::meat::types::AppId,
    spec: &'a AppSpec,
    /// A stop or the autoscaler's replica count, over the spec's.
    override_replicas: Option<u32>,
    /// Replicas the app should have.
    want: usize,
    /// Every committed placement still holds and there are `want` of them.
    converged: bool,
    /// A daemon set's committed copies on nodes that aren't eligible now but
    /// still hold, such as a stale node within its grace (D28).
    held_daemons: Vec<crate::meat::types::Placement>,
}

/// The first placement `decisions` adds on a node that isn't in `live`.
///
/// One `committed` already holds (same app, node and ordinal) is no addition,
/// whatever its resources: a replica with nowhere to go stays recorded on its
/// dead node, and refusing it there held back every other app's placements.
fn added_on_a_node_that_left<'a>(
    decisions: &'a [crate::meat::types::SchedulingDecision],
    committed: &HashMap<crate::meat::types::AppId, Vec<crate::meat::types::Placement>>,
    live: &HashSet<NodeId>,
) -> Option<(
    &'a crate::meat::types::AppId,
    &'a crate::meat::types::Placement,
)> {
    decisions.iter().find_map(|decision| {
        let before = committed
            .get(&decision.app_id)
            .map_or(&[][..], Vec::as_slice);
        decision
            .placements
            .iter()
            .filter(|p| !live.contains(&p.node_id))
            .find(|p| {
                !before
                    .iter()
                    .any(|held| held.node_id == p.node_id && held.ordinal == p.ordinal)
            })
            .map(|p| (&decision.app_id, p))
    })
}

/// Whether `planned` (in ordinal order) is exactly what `committed` already
/// says, in whatever order it was committed.
fn same_placements(
    committed: &[crate::meat::types::Placement],
    planned: &[crate::meat::types::Placement],
) -> bool {
    let mut committed = committed.to_vec();
    committed.sort_by_key(|p| p.ordinal);
    committed == planned
}

/// Give an app's placements their cluster-wide ordinals, distinct within the
/// app (#398), lowest first.
///
/// `kept` placements already hold theirs. Each `added` one takes the ordinal
/// its node held in `previous` while that's still free, which keeps a daemon
/// set's replica on a node numbered as it was when the set is re-placed
/// whole. Any other takes the lowest free ordinal: the one a lost replica
/// gave up, or the next one up on a scale-up.
///
/// `reserved` ordinals are never free: they belong to replicas a forced
/// drain holds stopped (#3227). The pass never keeps a placement under such
/// an ordinal, so a new replica given one would be dropped and placed again
/// every tick, under the stopped replica's name.
///
/// Also returns the ordinal each of `added` got, in `added`'s order, so the
/// scheduler's reasons can be matched to the instances they name.
fn number_placements(
    previous: &[crate::meat::types::Placement],
    kept: Vec<crate::meat::types::Placement>,
    added: Vec<crate::meat::types::Placement>,
    reserved: &HashSet<u32>,
) -> (Vec<crate::meat::types::Placement>, Vec<u32>) {
    let mut taken: HashSet<u32> = kept
        .iter()
        .map(|p| p.ordinal)
        .chain(reserved.iter().copied())
        .collect();
    let mut placements = kept;
    let mut ordinals = vec![0u32; added.len()];
    let mut unnumbered = Vec::new();
    for (index, mut placement) in added.into_iter().enumerate() {
        let held = previous
            .iter()
            .find(|p| p.node_id == placement.node_id && !taken.contains(&p.ordinal));
        match held {
            Some(held) => {
                placement.ordinal = held.ordinal;
                taken.insert(held.ordinal);
                ordinals[index] = held.ordinal;
                placements.push(placement);
            }
            None => unnumbered.push((index, placement)),
        }
    }
    let mut free = (0u32..).filter(|ordinal| !taken.contains(ordinal));
    for (index, mut placement) in unnumbered {
        // `free` is endless: there are fewer placements than u32 ordinals.
        placement.ordinal = free.next().unwrap_or(u32::MAX);
        ordinals[index] = placement.ordinal;
        placements.push(placement);
    }
    placements.sort_by_key(|p| p.ordinal);
    (placements, ordinals)
}

/// For each node and host port, the host apps committed there on it, in
/// id order (#2611).
fn committed_host_ports(
    desired: &crate::council::types::DesiredState,
) -> HashMap<(NodeId, u16), BTreeSet<crate::meat::types::AppId>> {
    let mut sharers: HashMap<(NodeId, u16), BTreeSet<crate::meat::types::AppId>> = HashMap::new();
    for (app_id, placements) in &desired.scheduling {
        let Some(port) = desired
            .apps
            .get(app_id)
            .and_then(crate::meat::filter::host_port)
        else {
            continue;
        };
        for placement in placements {
            sharers
                .entry((placement.node_id.clone(), port))
                .or_default()
                .insert(app_id.clone());
        }
    }
    sharers
}

/// The ordinals of `app_id`'s `placements` that can't hold its host port
/// on their node (#2611). Placement keeps a host app to one instance per
/// port per node, but a spec change can still pile them up: an image app
/// with stacked replicas becomes an `exec` app, a host app gains a port, or
/// one moves to a port another host app on its node holds. The node refuses
/// or fails to bind those for good, and none of that is a capacity refusal,
/// so nothing else moves them.
///
/// The tie-breaks keep the older holder, deterministically, so two apps
/// never take turns: of one app's copies on a node, the lowest ordinal; of
/// different apps, whichever the node reports holding the port, or, before
/// any report, the first committed there by app id.
fn host_port_collisions(
    app_id: &crate::meat::types::AppId,
    spec: &AppSpec,
    placements: &[crate::meat::types::Placement],
    sharers: &HashMap<(NodeId, u16), BTreeSet<crate::meat::types::AppId>>,
    cache: &ClusterStateCache,
) -> HashSet<u32> {
    let Some(port) = crate::meat::filter::host_port(spec) else {
        return HashSet::new();
    };
    let mut first_on: HashMap<&NodeId, u32> = HashMap::new();
    for placement in placements {
        let first = first_on
            .entry(&placement.node_id)
            .or_insert(placement.ordinal);
        *first = (*first).min(placement.ordinal);
    }
    placements
        .iter()
        .filter(|placement| {
            let node = &placement.node_id;
            let holds = match cache.reported_port_holder(node, port) {
                Some(holder) => holder == app_id,
                None => sharers
                    .get(&(node.clone(), port))
                    .and_then(|apps| apps.first())
                    .is_none_or(|first| first == app_id),
            };
            first_on.get(node) != Some(&placement.ordinal) || !holds
        })
        .map(|placement| placement.ordinal)
        .collect()
}

/// Record in `cache` exactly the replicas of `app_id` that `kept` places on
/// each node, so the scheduler spreads what it adds around them.
fn count_kept_replicas(
    cache: &mut ClusterStateCache,
    app_id: &crate::meat::types::AppId,
    kept: &[crate::meat::types::Placement],
) {
    for node_id in cache.node_ids() {
        let count = kept.iter().filter(|p| p.node_id == node_id).count();
        cache.set_replicas(&node_id, app_id, u32::try_from(count).unwrap_or(u32::MAX));
    }
}

/// What returning an app to the nodes that hold its volumes came to.
enum HomeOutcome {
    /// Replicas reserved on their volumes' nodes; empty when the app has no
    /// managed volume or all its nodes were decommissioned, so the scheduler
    /// places it freely.
    Placed(Vec<crate::meat::types::Placement>),
    /// A node holding the app's volumes is still in the cluster but can't
    /// take it right now. Placing it elsewhere would start it on an empty
    /// volume, so it waits. Every home that can't, and why.
    Wait(HomeProblems),
}

/// The leader's view of the nodes a returning app's volumes live on.
struct VolumeHome<'a> {
    cache: &'a mut ClusterStateCache,
    alive: &'a HashSet<NodeId>,
    suspect: &'a HashSet<NodeId>,
    unheard: &'a HashSet<NodeId>,
    dns_required: bool,
}

impl VolumeHome<'_> {
    /// Reserve up to `missing` replicas of `app_id` on `homes`, the nodes
    /// that hold the volumes of its replicas with no placement.
    ///
    /// Only decommissioning the node releases a home: that writes off its
    /// volumes. (A move, a restore and a failover change the home itself.)
    /// Anything else makes the app wait, because its data is still there: the
    /// node being out of the cluster (a bun restart announces Left, a reboot
    /// goes Suspect then Dead, #423), its labels not heard yet (#3454) or no
    /// longer the ones the app requires (#3457), a stale or missing report,
    /// not ready, cordoned, or full.
    ///
    /// One home that has to wait holds the whole app back: its other
    /// replicas stay as they are until it has an answer. The council keeps
    /// the home on record meanwhile ([`record_homes`]).
    fn reserve(
        self,
        app_id: &crate::meat::types::AppId,
        spec: &AppSpec,
        homes: &BTreeMap<u32, NodeId>,
        missing: usize,
    ) -> HomeOutcome {
        let outcome = self.judge(spec, homes, missing);
        // Reserve only once every home is known to fit, so a wait leaves
        // no phantom reservation behind for the rest of the pass.
        if let HomeOutcome::Placed(placed) = &outcome {
            for placement in placed {
                self.cache
                    .reserve(&placement.node_id, app_id, &placement.resources);
            }
        }
        outcome
    }

    /// What [`reserve`](Self::reserve) would come to, reserving nothing. It
    /// judges every home, past the first that has to wait, so a reader can be
    /// told how many there are.
    fn judge(&self, spec: &AppSpec, homes: &BTreeMap<u32, NodeId>, missing: usize) -> HomeOutcome {
        let resources = scheduler_resources(spec);
        let required = spec
            .placement
            .as_ref()
            .map(|p| crate::meat::scheduler::parse_label_list(&p.required))
            .unwrap_or_default();
        let mut placed = Vec::new();
        let mut waits = HomeProblems::new();
        // What this app already asks of each home: two replicas can share a
        // node, and each fitting alone doesn't mean both fit (#2052).
        let mut demand: HashMap<&NodeId, Resources> = HashMap::new();
        // Each home gets back the ordinal its replica had (#398).
        for (&ordinal, node_id) in homes.iter().take(missing) {
            let asked = demand.entry(node_id).or_default();
            match self.wait_for(node_id, spec, &required, asked.saturating_add(&resources)) {
                Some(code) => {
                    waits.insert(ordinal, (node_id.clone(), code));
                }
                None => {
                    *asked = asked.saturating_add(&resources);
                    placed.push(crate::meat::types::Placement {
                        node_id: node_id.clone(),
                        resources,
                        ordinal,
                    });
                }
            }
        }
        if waits.is_empty() {
            HomeOutcome::Placed(placed)
        } else {
            HomeOutcome::Wait(waits)
        }
    }

    /// Why `node_id` can't take a replica of `spec` now, with `asked` the
    /// room the app would need there in all; `None` when it can.
    fn wait_for(
        &self,
        node_id: &NodeId,
        spec: &AppSpec,
        required: &BTreeMap<String, String>,
        asked: Resources,
    ) -> Option<HomeProblemCode> {
        if self.suspect.contains(node_id) || !self.alive.contains(node_id) {
            return Some(HomeProblemCode::Away);
        }
        let Some(node) = self.cache.get_node(node_id) else {
            return Some(HomeProblemCode::Unreported);
        };
        match node.labels.compare(required) {
            LabelMatch::Matches => {}
            LabelMatch::Differs => return Some(HomeProblemCode::LabelsDiffer),
            LabelMatch::Unknown => return Some(HomeProblemCode::LabelsUnheard),
        }
        if self.unheard.contains(node_id) {
            return Some(HomeProblemCode::Unreported);
        }
        if !node_can_run(node, spec, self.dns_required) {
            return Some(HomeProblemCode::NotReady);
        }
        if node.cordoned {
            return Some(HomeProblemCode::Cordoned);
        }
        (!node.can_fit(&asked)).then_some(HomeProblemCode::NoRoom)
    }
}

/// Whether an existing placement can stay where it is: its node is alive and
/// ready and can enforce what the spec needs.
///
/// A live node that hasn't reported to this leader yet keeps its placements,
/// and so does one in `unheard`, whose state report has arrived but whose
/// readiness or capability evidence hasn't, or whose readiness says it is
/// still in its first start (a Bun that just restarted, #1449). A new leader hears from nodes
/// over several seconds, one report at a time, and a node whose report went
/// to a council member that just died can take longer still; "not heard from
/// yet" is not evidence of trouble, and moving its replicas would restart
/// healthy workloads. A node whose reports went stale keeps them too, but
/// only for the stale-node grace (D28): once it is in `lapsed`, they move. A
/// node that reported not ready or not capable loses them at once. (A
/// managed-volume app's placement never gets this far: [`Liveness::keeps`]
/// keeps it.)
fn placement_holds(
    placement: &crate::meat::types::Placement,
    spec: &AppSpec,
    cache: &ClusterStateCache,
    liveness: &Liveness<'_>,
) -> bool {
    let node_id = &placement.node_id;
    // Suspicion is gossip's "missed a probe", not "gone": SWIM gives the
    // node its suspicion timeout to refute it. Moving its replicas now would
    // stop healthy ones for a late ack (#346).
    if liveness.suspect.contains(node_id) {
        return true;
    }
    if liveness.lost(node_id) {
        return false;
    }
    if liveness.unheard.contains(node_id) {
        return true;
    }
    cache
        .get_node(node_id)
        .is_none_or(|node| node_can_run(node, spec, liveness.dns_required))
}

/// What a pass knows about the cluster's members, for deciding which
/// committed placements stay where they are.
struct Liveness<'a> {
    alive: &'a HashSet<NodeId>,
    suspect: &'a HashSet<NodeId>,
    unheard: &'a HashSet<NodeId>,
    /// Alive nodes whose reports have been stale for longer than the grace.
    lapsed: &'a HashSet<NodeId>,
    /// Decommissioned nodes, whose volumes the operator has written off.
    retired: &'a HashSet<NodeId>,
    /// Nodes an OS rollout is draining or updating. A host-path app's
    /// replica stays on one through the reboot (#2120).
    os_rollout_cordoned: &'a HashSet<NodeId>,
    /// Nodes being drained (#656). What can't move stays on one, and so
    /// does a daemon set's copy; what can move is surged off by the pass.
    drained: &'a HashSet<NodeId>,
    /// Replicas a forced drain stopped, which stay stopped until it ends.
    forced: &'a HashSet<(crate::meat::types::AppId, u32)>,
    dns_required: bool,
}

impl Liveness<'_> {
    /// Whether `node_id` has gone: gossip no longer lists it alive, or its
    /// reports lapsed past the grace. A suspect node hasn't gone yet: SWIM
    /// gives it its suspicion timeout to refute.
    fn lost(&self, node_id: &NodeId) -> bool {
        !self.suspect.contains(node_id)
            && (!self.alive.contains(node_id) || self.lapsed.contains(node_id))
    }

    /// Whether a committed placement stays on its node this pass.
    ///
    /// A managed-volume app stays on its home whatever its node is doing
    /// (#423), even when its new request no longer fits there or the node no
    /// longer has the labels it requires (#3457): its data is there. For any
    /// other app a changed hard selector is the one spec change that moves a
    /// replica, because the operator asked for other nodes. Labels this
    /// leader hasn't heard yet say nothing about that (#3454). A
    /// host-path app stays on a node an OS rollout is updating (#2120). Any other
    /// replica stays while its node holds it and still has room for the
    /// request it makes now (#434), unless the node reported it couldn't
    /// start this replica: job leases may have taken the room since it was
    /// placed. A refusal names the ordinals the node couldn't start, so a
    /// refused scale-up moves only the replicas it tried to add, and the
    /// ones already running beside them stay (#971).
    fn keeps(
        &self,
        app_id: &crate::meat::types::AppId,
        placement: &crate::meat::types::Placement,
        spec: &AppSpec,
        cache: &ClusterStateCache,
    ) -> bool {
        if self.forced.contains(&(app_id.clone(), placement.ordinal)) {
            return false;
        }
        // Before the labels: they say where a replica may be placed, never
        // that its data should be given up.
        if keeps_volume_home(placement, spec, self.retired) {
            return true;
        }
        let required = spec
            .placement
            .as_ref()
            .map(|p| crate::meat::scheduler::parse_label_list(&p.required))
            .unwrap_or_default();
        if cache
            .get_node(&placement.node_id)
            .is_some_and(|node| node.labels.compare(&required) == LabelMatch::Differs)
        {
            return false;
        }
        if has_host_path_volume(spec) && self.os_rollout_cordoned.contains(&placement.node_id) {
            return true;
        }
        // A drain moves only what can restart elsewhere; the rest stays
        // until it ends or is forced (#656). A drained node that has gone
        // loses it like any other, below.
        if self.drained.contains(&placement.node_id)
            && !self.lost(&placement.node_id)
            && !crate::cluster::drain::surges(spec)
        {
            return true;
        }
        if cache.capacity_refused(&placement.node_id, app_id, placement.ordinal) {
            return false;
        }
        placement_holds(placement, spec, cache, self) && admits_in_place(placement, spec, cache)
    }
}

/// Whether `placement`'s node has room for the spec's current request once
/// the footprint the placement was committed with is credited back: a
/// resized replica replaces the old one rather than running beside it. A
/// node the leader has no report for keeps it, as [`placement_holds`] does.
fn admits_in_place(
    placement: &crate::meat::types::Placement,
    spec: &AppSpec,
    cache: &ClusterStateCache,
) -> bool {
    let requested = scheduler_resources(spec);
    if placement.resources == requested {
        return true;
    }
    cache.get_node(&placement.node_id).is_none_or(|node| {
        let others = node.allocated.saturating_sub(&placement.resources);
        node.allocatable.saturating_sub(&others).fits(&requested)
    })
}

/// The footprint each node's committed placement of `app_id` was admitted
/// with. A daemon set credits these back when it is re-planned, so its own
/// running copy doesn't count against the copy that replaces it (#433).
fn committed_footprints(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
) -> HashMap<NodeId, Resources> {
    desired
        .scheduling
        .get(app_id)
        .map(|placements| {
            placements
                .iter()
                .map(|p| (p.node_id.clone(), p.resources))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a managed-volume app's placement stays put whatever its node is
/// doing: its replacement would start on an empty volume while the data sits
/// on that node. Restarting, rebooting, Dead and not-ready nodes all keep it
/// (#423), and so does one without the labels the app requires (#3457); only
/// decommissioning the node releases it.
fn keeps_volume_home(
    placement: &crate::meat::types::Placement,
    spec: &AppSpec,
    retired: &HashSet<NodeId>,
) -> bool {
    has_managed_volume(spec) && !retired.contains(&placement.node_id)
}

/// The homes of `app_id`'s replicas that are out of the cluster, among those
/// the pass doesn't try to start a replica on: a placed replica stays with
/// its data whatever its node is doing (#423), so nothing else would say that
/// the node has gone. A node gossip only suspects hasn't.
///
/// A home whose replica a forced drain holds stopped doesn't count while
/// another replica runs: that one waits for the uncordon, whatever its node is
/// doing. The homes the pass does try are [`VolumeHome::judge`]'s.
fn homes_gone(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
    spec: &AppSpec,
    alive: &HashSet<NodeId>,
    suspect: &HashSet<NodeId>,
) -> HomeProblems {
    let awaited = awaited_homes(desired, app_id, spec);
    homes_by_ordinal(desired, app_id, spec)
        .into_iter()
        .filter(|(ordinal, _)| !awaited.contains_key(ordinal))
        .filter(|(ordinal, _)| !held_beside_others(desired, app_id, *ordinal))
        .filter(|(_, node)| !alive.contains(node) && !suspect.contains(node))
        .map(|(ordinal, node)| (ordinal, (node, HomeProblemCode::Away)))
        .collect()
}

/// Every node that holds `app_id`'s managed volumes, live or not, in ordinal
/// order without repeats: the nodes of [`homes_by_ordinal`].
pub(crate) fn volume_homes(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
    spec: &AppSpec,
) -> Vec<NodeId> {
    let mut unique: Vec<NodeId> = Vec::new();
    for node in homes_by_ordinal(desired, app_id, spec).into_values() {
        if !unique.contains(&node) {
            unique.push(node);
        }
    }
    unique
}

/// The node that holds each replica of `app_id`'s managed volumes, live or
/// not: where the replica is placed, or when it isn't (the app is stopped,
/// or a forced drain holds the replica stopped), where it last ran. Less any
/// decommissioned node. Empty for an app without a managed volume.
pub(crate) fn homes_by_ordinal(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
    spec: &AppSpec,
) -> BTreeMap<u32, NodeId> {
    if !has_managed_volume(spec) {
        return BTreeMap::new();
    }
    let mut homes = desired
        .last_placed_nodes
        .get(app_id)
        .cloned()
        .unwrap_or_default();
    homes.extend(placed_nodes(desired, app_id));
    let retired = &desired.security_state.crl.retired_nodes;
    homes.retain(|_, node| !retired.contains_key(&node.0));
    homes
}

/// The homes the scheduler may start a replica on again: those of replicas
/// with no placement, less the ones a forced drain holds stopped (#3488).
fn awaited_homes(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
    spec: &AppSpec,
) -> BTreeMap<u32, NodeId> {
    let placed = placed_nodes(desired, app_id);
    let mut homes = homes_by_ordinal(desired, app_id, spec);
    homes.retain(|ordinal, _| {
        !placed.contains_key(ordinal)
            && !crate::cluster::drain::is_forced_stop(desired, app_id, *ordinal)
    });
    homes
}

/// Whether a forced drain holds `app_id`'s replica `ordinal` stopped while
/// another of its replicas is placed.
fn held_beside_others(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
    ordinal: u32,
) -> bool {
    let placed = placed_nodes(desired, app_id);
    !placed.is_empty()
        && !placed.contains_key(&ordinal)
        && crate::cluster::drain::is_forced_stop(desired, app_id, ordinal)
}

/// The node each of `app_id`'s replicas is placed on, by ordinal.
fn placed_nodes(
    desired: &crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
) -> BTreeMap<u32, NodeId> {
    desired
        .scheduling
        .get(app_id)
        .into_iter()
        .flatten()
        .map(|placement| (placement.ordinal, placement.node_id.clone()))
        .collect()
}

/// Bring `last_placed_nodes` in line with `app_id`'s placements and the
/// count it asks for. The council calls this in every entry that changes
/// either, and it reads replicated state only.
///
/// Each placed replica's home is where it's placed. A replica the app still
/// wants but that has no placement keeps the home it had: a forced drain
/// holds it stopped, or it hasn't come back from one yet (#3488). That's for
/// an app with a managed volume only, since any other leaves nothing behind;
/// but while a drain holds a replica stopped on one, taking the volume out
/// of the spec doesn't lose its home, so putting it back finds the data. A
/// scale-down gives up such homes first, the highest ordinals before the
/// lowest, as it does the stops themselves ([`held_stops`]). With nothing
/// placed at all (`relish stop`), the record stays as it is.
///
/// [`held_stops`]: crate::cluster::drain::held_stops
pub(crate) fn record_homes(
    desired: &mut crate::council::types::DesiredState,
    app_id: &crate::meat::types::AppId,
) {
    let mut homes = placed_nodes(desired, app_id);
    if homes.is_empty() {
        return;
    }
    let recorded = desired.last_placed_nodes.get(app_id);
    let spec = desired.apps.get(app_id);
    let has_volume = spec.is_some_and(has_managed_volume);
    let wanted = spec
        .and_then(|spec| crate::cluster::drain::declared_replicas(desired, app_id, spec))
        .map_or(0, |replicas| replicas as usize);
    let unplaced: Vec<(u32, NodeId)> = recorded
        .into_iter()
        .flatten()
        .filter(|(ordinal, _)| !homes.contains_key(ordinal))
        .filter(|(ordinal, _)| {
            has_volume || crate::cluster::drain::holds_volume_data(desired, app_id, **ordinal)
        })
        .filter(|(_, node)| {
            let retired = &desired.security_state.crl.retired_nodes;
            !retired.contains_key(&node.0)
        })
        .take(wanted.saturating_sub(homes.len()))
        .map(|(ordinal, node)| (*ordinal, node.clone()))
        .collect();
    homes.extend(unplaced);
    if recorded != Some(&homes) {
        desired.last_placed_nodes.insert(app_id.clone(), homes);
    }
}

/// Whether a fixed-size app keeps state in a managed volume, which lives on
/// the node it runs on. A daemon set runs on every eligible node anyway, so
/// there is nowhere else for its volume to be.
pub(crate) fn has_managed_volume(spec: &AppSpec) -> bool {
    matches!(spec.replicas, Replicas::Fixed(_))
        && spec.volumes.iter().any(|volume| volume.source.is_none())
}

/// Whether an app bind-mounts a path from its node's own disk (a volume
/// with a `source`). Its data may be on that node, so an OS rollout leaves
/// it there to wait out the reboot (#2120). Outside a rollout it can move:
/// the path may be shared storage every node mounts.
pub(crate) fn has_host_path_volume(spec: &AppSpec) -> bool {
    spec.volumes.iter().any(|volume| volume.source.is_some())
}

/// Whether an app stays on its node while an OS rollout updates that node,
/// rather than moving elsewhere: its data lives there, in a managed volume
/// or a host path.
pub(crate) fn stays_through_os_rollout(spec: &AppSpec) -> bool {
    has_managed_volume(spec) || has_host_path_volume(spec)
}

/// Whether a reported node is ready and can enforce what `spec` needs.
fn node_can_run(
    node: &crate::meat::cluster_state::SchedulerNodeState,
    spec: &AppSpec,
    dns_required: bool,
) -> bool {
    crate::meat::filter::node_can_run(
        node,
        &crate::meat::filter::WorkloadRequirements::for_app(spec, dns_required),
    )
}

/// Whether any member the scheduler plans over has a stale report. Only
/// members count: the aggregator keeps a deadline for every gossip member,
/// including retired ones the scheduler has already filtered out, and a node
/// that never reports again mustn't block capacity admission for good.
fn has_stale_member(members: &[MembershipSnapshot], reports: &AggregatedState) -> bool {
    members
        .iter()
        .any(|member| !reports.report_is_fresh(&member.node_id))
}

/// The members gossip currently puts in `state`.
fn nodes_in_state(members: &[MembershipSnapshot], state: NodeState) -> HashSet<NodeId> {
    members
        .iter()
        .filter(|member| member.state == state)
        .map(|member| member.node_id.clone())
        .collect()
}

/// The council's voters by node name, from its Raft metrics. During a
/// membership change openraft's config is joint (old and new voter sets
/// at once); this takes the union, so an assessment then reads one
/// majority over both rather than one per set, which is close enough for a
/// forecast and only lasts while the change commits.
fn council_voters(
    metrics: &openraft::RaftMetrics<u64, crate::council::types::CouncilNodeInfo>,
) -> BTreeSet<String> {
    let membership = metrics.membership_config.membership();
    membership
        .voter_ids()
        .filter_map(|id| membership.get_node(&id).map(|info| info.name.clone()))
        .collect()
}

/// The members a resilience assessment (#631) has no fresh evidence from,
/// each with why: not alive in gossip, alive with no fresh capacity report,
/// or not yet heard from. Any one makes the assessment unknown.
fn stale_for_assessment(
    members: &[MembershipSnapshot],
    pass: &PassMembers,
    cache: &ClusterStateCache,
) -> Vec<String> {
    let mut stale: Vec<String> = members
        .iter()
        .filter_map(|member| {
            let node = &member.node_id;
            if member.state != NodeState::Alive {
                Some(format!("{node} is {}", member.state))
            } else if cache.get_node(node).is_none() || pass.lapsed.contains(node) {
                Some(format!("{node} has no fresh report"))
            } else if pass.unheard.contains(node) {
                Some(format!("{node} hasn't said it's ready yet"))
            } else {
                None
            }
        })
        .collect();
    stale.sort();
    stale
}

/// Live nodes whose state report is fresh but whose readiness or capability
/// report this leader hasn't received yet, or whose readiness says they are
/// still starting (see [`still_starting`]). The three reports travel
/// separately, and a new leader starts with none of them, so for a moment a
/// healthy node looks unready; a Bun that has just restarted reports before
/// its API, DNS, ingress and registry are up (#1449). That's reason enough
/// not to place anything new there, but not to move what it already runs.
fn unheard_nodes(
    alive: &HashSet<NodeId>,
    reports: &AggregatedState,
    grace: Duration,
) -> HashSet<NodeId> {
    alive
        .iter()
        .filter(|node| reports.reports.contains_key(*node))
        .filter(|node| !reports.stale_nodes.contains(*node))
        .filter(|node| {
            match (
                reports.readiness.get(*node),
                reports.capabilities.get(*node),
            ) {
                (Some(readiness), Some(_)) => still_starting(&readiness.evidence, grace),
                _ => true,
            }
        })
        .cloned()
        .collect()
}

/// Whether a node that isn't ready is only coming up: every critical
/// subsystem it is waiting on is in its first start (`Starting`, never
/// rebuilt) and has been for less than `grace`. Both timestamps are the
/// node's own, so clock skew between nodes doesn't enter. A degraded or
/// stopped subsystem, one being rebuilt after a failure, or a start that
/// outlasts the grace is evidence the node can't run its work.
fn still_starting(
    evidence: &crate::bun::readiness::NodeReadinessEvidence,
    grace: Duration,
) -> bool {
    use crate::bun::readiness::SubsystemState;
    if evidence.ready {
        return false;
    }
    let grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
    let mut waiting = evidence
        .subsystems
        .iter()
        .filter(|subsystem| subsystem.critical && subsystem.state != SubsystemState::Ready)
        .peekable();
    waiting.peek().is_some()
        && waiting.all(|subsystem| {
            subsystem.state == SubsystemState::Starting
                && subsystem.restart_count == 0
                && evidence
                    .observed_at_unix_ms
                    .saturating_sub(subsystem.state_since_unix_ms)
                    < grace_ms
        })
}

/// The per-replica resources an app requests, for quota accounting. Mirrors
/// the scheduler's `extract_resources` (request values, zero when unset).
fn scheduler_resources(spec: &AppSpec) -> Resources {
    crate::meat::admission::app_requests(spec)
}

/// Each autoscaled app's override, keyed by its `name/namespace` string as
/// desired state stores it. Built once per pass, so finding an app's
/// override is one lookup, not a scan of the list with an allocation per
/// entry (#2458).
fn autoscale_overrides(desired: &crate::council::types::DesiredState) -> HashMap<&str, u32> {
    desired
        .autoscale_overrides
        .iter()
        .map(|(app, replicas)| (app.as_str(), *replicas))
        .collect()
}

/// The replica count the scheduler should target for an app: the
/// autoscale override if the autoscaler set one, else the spec's own
/// count (daemon sets fan out to every alive node).
fn effective_replicas(spec: &AppSpec, override_replicas: Option<u32>, alive_count: usize) -> usize {
    match (override_replicas, spec.replicas) {
        (Some(n), _) => n as usize,
        (None, Replicas::Fixed(n)) => n as usize,
        (None, Replicas::DaemonSet) => alive_count,
    }
}

/// Spawn the leader's autoscale loop (L3).
///
/// Every `interval`, on the leader, for each app with an
/// `[autoscale]` section: query the app's metric from the rollup store,
/// run the (tested) `evaluate` decision function, and commit an
/// `AutoscaleOverride` to Raft when a scale is warranted. The scheduler
/// then re-places at the new replica count.
///
/// This task reads async Raft state and metrics, then drives the pure
/// `AutoscaleConfig::from_spec`, `evaluate` and `AutoscaleTracker` functions.
/// Tracker changes follow confirmed Raft writes, so refusal can be retried.
///
/// An app with no metrics can't be evaluated. Once that has lasted longer
/// than its window plus [`METRICS_GAP_GRACE`], the loop logs it and records
/// an `autoscale` warning event in `events`, and an info event when the
/// metrics come back (#2882). It used to skip such an app without a word.
///
/// [`METRICS_GAP_GRACE`]: crate::meat::autoscaler::METRICS_GAP_GRACE
pub fn spawn_autoscaler(
    council: Arc<CouncilNode>,
    rollup_store: Arc<tokio::sync::RwLock<crate::mayo::rollup_store::RollupStore>>,
    reports: watch::Receiver<AggregatedState>,
    interval: Duration,
    events: Option<Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
    shutdown: CancellationToken,
) {
    use crate::meat::autoscaler::{AutoscaleConfig, AutoscaleTracker, MetricsGapTracker, evaluate};

    tokio::spawn(async move {
        let mut tracker = AutoscaleTracker::default();
        let mut gaps = MetricsGapTracker::default();
        let mut read_failing = false;
        let mut tick = tokio::time::interval(interval);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            if !council.is_leader().await {
                gaps.clear();
                continue;
            }

            let desired = council.desired_state().await;
            forget_unscaled_apps(&mut tracker, &mut gaps, &desired);
            let overrides = autoscale_overrides(&desired);
            let mut scaled = Vec::new();
            for (app_id, spec) in &desired.apps {
                let Some(autoscale) = &spec.autoscale else {
                    continue;
                };
                let config = match AutoscaleConfig::from_spec(autoscale, spec.cpu, spec.memory) {
                    Ok(config) => config,
                    Err(e) => {
                        // Config validation catches this on apply, so a bad
                        // block shouldn't reach here — log and skip if it does.
                        crate::diag!("autoscaler: invalid [autoscale] for {app_id}: {e}");
                        continue;
                    }
                };

                // Baseline the tracker at the current effective replica
                // count (override if one exists, else the spec's).
                let baseline = overrides
                    .get(app_id.to_string().as_str())
                    .copied()
                    .unwrap_or(match spec.replicas {
                        Replicas::Fixed(n) => n,
                        Replicas::DaemonSet => continue, // daemon sets don't autoscale
                    });
                scaled.push((app_id, config, baseline));
            }

            // Utilisation of each app's request over its CONFIGURED window
            // (was hardcoded to five minutes regardless of the spec), all
            // read from one snapshot of the store (#2530).
            let wanted: Vec<_> = scaled
                .iter()
                .map(|(app_id, config, _)| (*app_id, config))
                .collect();
            // Copied out of the watch in one statement: no borrow is held
            // across the read below.
            let starting = StartingInstances::from_reports(&reports.borrow());
            let reading = apps_metric_utilisation(&rollup_store, &wanted, &starting).await;
            read_failing = note_metrics_read_error(read_failing, reading.error.as_deref());
            let metrics = reading.values;
            for (app_id, config, baseline) in &scaled {
                let (app_id, config, baseline) = (*app_id, config, *baseline);
                let now = std::time::Instant::now();
                let metric = metrics.get(app_id).copied();
                note_metrics_gap(
                    &mut gaps,
                    app_id,
                    config,
                    // A warming fleet has metrics, just none to scale on.
                    metric.is_some() || reading.warming.contains(app_id),
                    now,
                    events.as_ref(),
                )
                .await;
                let Some(metric) = metric else {
                    continue;
                };

                let state = tracker.get_or_insert(app_id, baseline);
                // Keep the tracker's current in sync with cluster truth
                // (another leader may have scaled while we were a follower).
                state.current_replicas = baseline;
                if let Some(decision) = evaluate(app_id, config, state, metric, now) {
                    // Commit FIRST, start the cooldown only after the write
                    // succeeds (DEP8). The old code applied the decision —
                    // and thus started the cooldown — before the Raft write,
                    // so a failed write would suppress the next real attempt
                    // for a whole cooldown while nothing actually scaled.
                    let written = council
                        .write_within(
                            SCHEDULER_WRITE_TIMEOUT,
                            RaftRequest::AutoscaleOverride {
                                app_id: app_id.clone(),
                                replicas: decision.to,
                                reason: decision.reason.clone(),
                            },
                        )
                        .await;
                    record_autoscale_write(&mut tracker, &decision, now, written);
                }
            }
        }
    });
}

/// Forget every app the autoscaler tracks that no longer autoscales: one
/// deleted, or applied again without `[autoscale]`. Its cooldown must not
/// hold back an app created later under the same name, and the tracker must
/// not grow with every app name that ever autoscaled (#2434). An app deleted
/// and applied again within one autoscale interval keeps its entry: the loop
/// never sees it leave.
fn forget_unscaled_apps(
    tracker: &mut crate::meat::autoscaler::AutoscaleTracker,
    gaps: &mut crate::meat::autoscaler::MetricsGapTracker,
    desired: &crate::council::types::DesiredState,
) {
    let autoscaled: HashSet<crate::meat::types::AppId> = desired
        .apps
        .iter()
        .filter(|(_, spec)| spec.autoscale.is_some())
        .map(|(app_id, _)| app_id.clone())
        .collect();
    tracker.retain_apps(&autoscaled);
    gaps.retain_apps(&autoscaled);
}

/// Log a failure to read the rollup store once when it starts and once
/// when it clears, not on every tick. Returns whether reads are failing
/// now (#2882: the loop used to drop the error without a word).
fn note_metrics_read_error(was_failing: bool, error: Option<&str>) -> bool {
    match (was_failing, error) {
        (false, Some(error)) => {
            crate::diag!("autoscaler: could not read metrics from the rollup store: {error}");
        }
        (true, None) => crate::diag!("autoscaler: metrics readable from the rollup store again"),
        _ => {}
    }
    error.is_some()
}

/// Note whether `app_id` had metrics this tick, and report a gap that
/// outlasted the app's window plus [`METRICS_GAP_GRACE`]: one log line and
/// one warning event when it starts, one info event when it ends (#2882).
///
/// [`METRICS_GAP_GRACE`]: crate::meat::autoscaler::METRICS_GAP_GRACE
async fn note_metrics_gap(
    gaps: &mut crate::meat::autoscaler::MetricsGapTracker,
    app_id: &crate::meat::types::AppId,
    config: &crate::meat::autoscaler::AutoscaleConfig,
    has_metrics: bool,
    now: std::time::Instant,
    events: Option<&Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) {
    use crate::bun::events::{EventKind, EventSeverity};
    use crate::meat::autoscaler::{METRICS_GAP_GRACE, MetricsGapChange};

    let grace = config.evaluation_window.saturating_add(METRICS_GAP_GRACE);
    let Some(change) = gaps.observe(app_id, has_metrics, grace, now) else {
        return;
    };
    let series = config.metric.series_name();
    let mut details = BTreeMap::from([("series".to_string(), series.to_string())]);
    let (severity, message) = match change {
        MetricsGapChange::Started { silent_for } => {
            details.insert("silent_secs".to_string(), silent_for.as_secs().to_string());
            (
                EventSeverity::Warning,
                format!(
                    "autoscaler: no {series} for {app_id} in the last {} s; \
                     it can't scale until its metrics reach the leader",
                    silent_for.as_secs()
                ),
            )
        }
        MetricsGapChange::Ended => (
            EventSeverity::Info,
            format!("autoscaler: {series} for {app_id} is back; it scales again"),
        ),
    };
    crate::diag!("{message}");
    let Some(events) = events else {
        return;
    };
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    events.write().await.record_with_details(
        timestamp,
        EventKind::Autoscale,
        severity,
        Some(app_id.name.clone()),
        Some(app_id.namespace.clone()),
        None,
        message,
        details,
    );
}

/// Start the autoscaler's cooldown for `decision` once its override write
/// has come back. The state machine refuses an override for an app that
/// stopped autoscaling between the read and the write; that refusal is an
/// answer, not a scale, so only `Applied` starts the cooldown.
fn record_autoscale_write(
    tracker: &mut crate::meat::autoscaler::AutoscaleTracker,
    decision: &crate::meat::autoscaler::AutoscaleDecision,
    now: std::time::Instant,
    written: Result<CouncilResponse, crate::council::CouncilError>,
) {
    let app_id = &decision.app_id;
    match written {
        Ok(CouncilResponse::Applied { .. }) => tracker.apply_decision(decision, now),
        Ok(CouncilResponse::Refused { reason }) => {
            crate::diag!("autoscaler: council refused the override for {app_id}: {reason}")
        }
        Ok(other) => {
            crate::diag!(
                "autoscaler: unexpected council answer to the override for {app_id}: {other:?}"
            )
        }
        Err(e) => crate::diag!("autoscaler: failed to commit override for {app_id}: {e}"),
    }
}

/// What one autoscaler tick read from the rollup store.
#[derive(Debug, Default)]
struct MetricsReading {
    /// Each app's utilisation of its request. Apps with no data are left
    /// out.
    values: HashMap<crate::meat::types::AppId, f64>,
    /// Apps whose rows are all starting instances': warming, not missing.
    warming: HashSet<crate::meat::types::AppId>,
    /// Why the store couldn't be read, or one series couldn't be queried.
    error: Option<String>,
}

/// The instances the nodes report as still starting (#634, decision 9),
/// as `(node, namespace, app, ordinal)`.
///
/// A JVM or a model warming up burns CPU before it serves anything, so
/// counting it would make a scale-up raise the average it was meant to
/// lower, and the autoscaler would scale again. Kubernetes' HPA sets
/// such pods aside the same way. Only *starting* instances are left out: a
/// ready instance that went not ready under load is exactly the load the
/// autoscaler has to see.
#[derive(Debug, Default)]
struct StartingInstances(HashSet<(String, String, String, u32)>);

impl StartingInstances {
    /// The starting instances in the nodes' latest reports.
    fn from_reports(reports: &AggregatedState) -> Self {
        let mut starting = HashSet::new();
        for (node, report) in &reports.reports {
            for app in &report.running_apps {
                if app.health_status == crate::reporting::types::ReportHealthStatus::Starting {
                    starting.insert((
                        node.0.clone(),
                        app.namespace.clone(),
                        app.app_name.clone(),
                        app.instance_id,
                    ));
                }
            }
        }
        Self(starting)
    }

    /// Whether a metric row's labels (`node` and `instance`) name a
    /// starting instance.
    fn holds(&self, labels_json: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let Ok(labels) = serde_json::from_str::<serde_json::Value>(labels_json) else {
            return false;
        };
        let (Some(node), Some(instance)) = (
            labels.get("node").and_then(|node| node.as_str()),
            labels
                .get("instance")
                .and_then(|instance| instance.as_str()),
        ) else {
            return false;
        };
        crate::grill::InstanceIdentity::parse(instance).is_some_and(|identity| {
            self.0.contains(&(
                node.to_string(),
                identity.namespace,
                identity.app,
                identity.ordinal,
            ))
        })
    }
}

/// Average utilisation of each app's resource request over the app's
/// `[autoscale] evaluation_window`, as a fraction, from the leader's rollup
/// store, read now, leaving out the `starting` instances. See
/// [`apps_metric_utilisation_at`].
async fn apps_metric_utilisation(
    rollup_store: &tokio::sync::RwLock<crate::mayo::rollup_store::RollupStore>,
    apps: &[(
        &crate::meat::types::AppId,
        &crate::meat::autoscaler::AutoscaleConfig,
    )],
    starting: &StartingInstances,
) -> MetricsReading {
    let Some(now) = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
    else {
        return MetricsReading {
            error: Some("the system clock is before 1970".to_string()),
            ..MetricsReading::default()
        };
    };
    apps_metric_utilisation_at(rollup_store, apps, now, starting).await
}

/// Average utilisation of each app's resource request over the app's
/// `[autoscale] evaluation_window`, as a fraction, from the leader's rollup
/// store, as of `now` (Unix seconds). Apps with no data are left out.
///
/// Reads the per-instance series the node collector really records
/// (`process_cpu_percent`, percent of one core, or `process_memory_bytes`),
/// averages it across the app's instances and minutes, then divides by the
/// per-replica request: 1.0 means each replica uses exactly what it asked
/// for. The autoscaler used to query a series literally named `cpu`, which
/// nothing records, so it never scaled a real cluster.
///
/// The store's lock is held only to copy a snapshot, in one statement, and
/// the queries run on that (#2530): one per series the apps use, over the
/// longest window any of them asks for. The answer is per minute, so each
/// app then reads only the minutes inside its own window. The loop used to
/// hold the read lock through one query per app, and the aggregator's
/// ingest and flush waited behind it.
///
/// Tests pass a fixed `now`, so a minute boundary passing mid-test can't
/// move the window away from the minutes the test filled.
async fn apps_metric_utilisation_at(
    rollup_store: &tokio::sync::RwLock<crate::mayo::rollup_store::RollupStore>,
    apps: &[(
        &crate::meat::types::AppId,
        &crate::meat::autoscaler::AutoscaleConfig,
    )],
    now: u64,
    starting: &StartingInstances,
) -> MetricsReading {
    let mut reading = MetricsReading::default();
    if apps.is_empty() {
        return reading;
    }
    let window_start = |config: &crate::meat::autoscaler::AutoscaleConfig| {
        rollup_window_start(now, config.evaluation_window)
    };
    let mut series: BTreeMap<&str, u64> = BTreeMap::new();
    for (_, config) in apps {
        let start = window_start(config);
        series
            .entry(config.metric.series_name())
            .and_modify(|earliest| *earliest = (*earliest).min(start))
            .or_insert(start);
    }
    // The guard is a temporary of this statement: it's dropped at the end
    // of the `let`, before any query runs.
    let snapshot = match rollup_store.read().await.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(e) => {
            reading.error = Some(e.to_string());
            return reading;
        }
    };
    for (name, earliest) in series {
        let aggregates = match snapshot.query_cluster_aggregates(name, earliest, now).await {
            Ok(aggregates) => aggregates,
            Err(e) => {
                reading.error = Some(format!("{name}: {e}"));
                continue;
            }
        };
        for (app_id, config) in apps
            .iter()
            .filter(|(_, config)| config.metric.series_name() == name)
        {
            match app_utilisation(&aggregates, app_id, config, window_start(config), starting) {
                AppReading::Value(value) => {
                    reading.values.insert((*app_id).clone(), value);
                }
                AppReading::Warming => {
                    reading.warming.insert((*app_id).clone());
                }
                AppReading::Nothing => {}
            }
        }
    }
    reading
}

/// The earliest minute stamp an evaluation window of `window` reads at
/// `now`: the window, counted back from the newest complete minute.
///
/// A node rolls a minute up once it's over, stamps it with the minute's
/// start, and pushes it to the leader once a minute, at a moment set by
/// when that node started. So at `now` the newest complete minute,
/// `aligned - 60`, may not have reached the leader yet, while the one
/// before it, `aligned - 120`, always has. Counting from `now` (#2722's
/// `now - window - 60`) left a one-minute window holding only the newest
/// minute, so a leader whose 30 s ticks both fell before that node's push
/// read no data on every tick and never scaled the app (#2882). Counting
/// from the newest complete minute keeps the one before it in, so a window
/// is never empty, whatever the two nodes' phases.
fn rollup_window_start(now: u64, window: std::time::Duration) -> u64 {
    let minute = crate::mayo::rollup_generator::DEFAULT_ROLLUP_WINDOW_SECS;
    let newest_complete = (now - now % minute).saturating_sub(minute);
    newest_complete.saturating_sub(window.as_secs())
}

/// What one app's rows in a series' per-minute aggregates say.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AppReading {
    /// Its utilisation of its request, from the instances that aren't
    /// starting.
    Value(f64),
    /// It has rows in the window, but every one is a starting instance's:
    /// the fleet is warming, so there's nothing to scale on, and nothing
    /// missing either (review of #2958).
    Warming,
    /// It has no rows in the window.
    Nothing,
}

/// `app_id`'s reading from one series' per-minute `aggregates`, counting
/// only the minutes at or after `start` and only instances that aren't
/// `starting`.
fn app_utilisation(
    aggregates: &[crate::mayo::rollup_store::ClusterAggregate],
    app_id: &crate::meat::types::AppId,
    config: &crate::meat::autoscaler::AutoscaleConfig,
    start: u64,
    starting: &StartingInstances,
) -> AppReading {
    let mut total = 0.0;
    let mut n = 0u64;
    let mut warming = false;
    for agg in aggregates {
        if agg.count == 0 || agg.timestamp < start || !aggregate_is_for_app(&agg.labels, app_id) {
            continue;
        }
        if starting.holds(&agg.labels) {
            warming = true;
            continue;
        }
        total += agg.sum / f64::from(agg.count);
        n += 1;
    }
    if n > 0 {
        AppReading::Value(config.utilisation(total / n as f64))
    } else if warming {
        AppReading::Warming
    } else {
        AppReading::Nothing
    }
}

/// Whether a rollup aggregate's labels belong to exactly `app_id` (M26).
///
/// The collector labels per-app metrics with `app = "<namespace>/<app>"`
/// (`mayo::collector`). The old autoscaler used `labels.contains(bare_name)`,
/// a substring match that pooled `web` with `webhook`/`web-api` and merged the
/// same app name across namespaces. Parse the labels JSON and compare the
/// `app` field to the namespace-qualified id exactly.
fn aggregate_is_for_app(labels_json: &str, app_id: &crate::meat::types::AppId) -> bool {
    let qualified = format!("{}/{}", app_id.namespace, app_id.name);
    serde_json::from_str::<serde_json::Value>(labels_json)
        .ok()
        .and_then(|v| v.get("app").and_then(|a| a.as_str()).map(String::from))
        .is_some_and(|app_label| app_label == qualified)
}

/// The entry that publishes `next` as the endpoint catalogue, or `None`
/// when nothing changed or the withdrawal ledger is full. The state machine
/// plans with these exact inputs, so a full ledger would only commit
/// another refusal every tick.
///
/// The entry carries only the services that differ from the committed
/// catalogue (#2438): one backend's health flipping writes one service into
/// the Raft log, not every service in the cluster.
fn endpoint_publication(
    desired: &crate::council::types::DesiredState,
    next: crate::onion::catalog::EndpointCatalog,
) -> Option<RaftRequest> {
    if *desired.endpoint_catalog == next
        || matches!(
            desired.endpoint_withdrawals.plan_publication(
                &desired.endpoint_catalog,
                &next,
                &desired.endpoint_consumers,
            ),
            Err(crate::onion::withdrawal::WithdrawalError::CapacityReached)
        )
    {
        return None;
    }
    Some(RaftRequest::PublishEndpoints {
        expected_generation: desired.endpoint_withdrawals.generation,
        changes: Box::new(desired.endpoint_catalog.changes_to(&next)),
    })
}

/// Build the cluster-wide service endpoint catalogue from node reports.
///
/// Every node reports its `running_apps` (namespace, app, host port,
/// health) through the reporting tree; the leader already reads the
/// aggregated result. This walks those reports, groups the instances by
/// namespaced [`ServiceId`], and records each as a backend — the real node
/// IP from gossip membership, the host port and the health flag. The
/// declared container port comes from the desired-state `AppSpec` (a
/// report only carries the host port). VIPs are then allocated
/// cluster-wide by the catalogue, preserving existing allocations before
/// adding newcomers. Declared services retain their VIP even when reports
/// temporarily contain no running backend, and a live node that hasn't
/// reported under this leader yet keeps its committed backends.
///
/// Only services whose app declares a port appear: a portless app has no
/// VIP and nothing to resolve.
fn build_endpoint_catalog(
    members: &[MembershipSnapshot],
    reports: &AggregatedState,
    desired: &crate::council::types::DesiredState,
) -> Result<crate::onion::catalog::EndpointCatalog, crate::onion::types::OnionError> {
    use crate::onion::catalog::CatalogBackend;
    use crate::onion::service_id::ServiceId;
    use crate::reporting::types::ReportHealthStatus;

    // node_id -> its IPv4 address, from gossip membership.
    let node_ips: std::collections::HashMap<&NodeId, std::net::Ipv4Addr> = members
        .iter()
        .filter_map(|m| match m.address.ip() {
            std::net::IpAddr::V4(v4) => Some((&m.node_id, v4)),
            std::net::IpAddr::V6(_) => None,
        })
        .collect();

    // Qualified id -> (ServiceId, declared port, backends). A BTreeMap keyed
    // by the qualified string keeps the build deterministic.
    let mut grouped: BTreeMap<String, (ServiceId, u16, Vec<CatalogBackend>)> = desired
        .apps
        .iter()
        .filter_map(|(app, spec)| {
            spec.port.map(|port| {
                let id = ServiceId::new(&app.namespace, &app.name);
                (id.qualified(), (id, port, Vec::new()))
            })
        })
        .collect();
    for (node_id, report) in &reports.reports {
        if reports.stale_nodes.contains(node_id) {
            continue;
        }
        let Some(&node_ip) = node_ips.get(node_id) else {
            continue; // no known IP (departed, or IPv6-only) — can't route to it
        };
        for app in &report.running_apps {
            if desired
                .producer_retirements
                .blocks(&node_id.0, app.execution.as_ref())
            {
                continue;
            }
            let Some(host_port) = app.port else {
                continue; // portless instance: nothing to resolve
            };
            let service_id = ServiceId::new(&app.namespace, &app.app_name);
            // The declared container port lives in the desired spec.
            let app_id = crate::meat::types::AppId::new(&app.app_name, &app.namespace);
            let Some(declared_port) = desired.apps.get(&app_id).and_then(|s| s.port) else {
                continue;
            };
            let healthy = matches!(app.health_status, ReportHealthStatus::Healthy);
            grouped
                .entry(service_id.qualified())
                .or_insert((service_id, declared_port, Vec::new()))
                .2
                .push(CatalogBackend {
                    execution: app.execution.clone(),
                    node_id: node_id.0.clone(),
                    node_ip,
                    host_port,
                    healthy,
                });
        }
    }

    // A member gossip still counts, but that hasn't reported under this
    // leader, keeps the backends the committed catalogue gave it. A fresh
    // leader starts with no reports at all and a restarted agent takes a few
    // seconds to send its first, while the containers behind those backends
    // carry on serving. Dropping them would make every consumer's connect
    // hook refuse live services until the reports arrived. The node's own
    // report stays authoritative the moment it lands, and a producer
    // retirement still withdraws a backend here.
    for (qualified, service) in &desired.endpoint_catalog.services {
        let Some((_, _, backends)) = grouped.get_mut(qualified) else {
            continue; // no longer a declared service
        };
        for backend in &service.backends {
            let node_id = NodeId::new(&backend.node_id);
            let still_there = members.iter().any(|member| {
                member.node_id == node_id
                    && matches!(member.state, NodeState::Alive | NodeState::Suspect)
                    && member.address.ip() == std::net::IpAddr::V4(backend.node_ip)
            });
            if still_there
                && !reports.stale_nodes.contains(&node_id)
                && !reports.reports.contains_key(&node_id)
                && !desired
                    .producer_retirements
                    .blocks(&backend.node_id, backend.execution.as_ref())
            {
                backends.push(backend.clone());
            }
        }
    }

    // A departing service may still be present on a remote node. Reserve both
    // existing allocations and already-recorded withdrawals before probing.
    let reserved = desired.endpoint_withdrawals.reserved_vips().chain(
        desired
            .endpoint_catalog
            .services
            .values()
            .map(|service| service.vip),
    );
    let mut catalog = desired
        .endpoint_catalog
        .reconcile_reserving(grouped.into_values(), reserved)?;
    // Each caller's node enforces a service's `allow_from` in its connect
    // hook, so every node needs the list, not only the nodes running the
    // service (#2216). It comes from the spec, so a changed list reaches
    // the other nodes with the next catalogue, before the rollout finishes.
    for (qualified, service) in &mut catalog.services {
        service.allow_from = ServiceId::parse(qualified)
            .and_then(|id| {
                desired
                    .apps
                    .get(&crate::meat::types::AppId::new(&id.name, &id.namespace))
            })
            .and_then(|spec| spec.firewall.as_ref())
            .filter(|firewall| !firewall.allow_from.is_empty())
            .map(|firewall| firewall.allow_from.clone());
    }
    Ok(catalog)
}

/// Build the scheduler's view of the cluster from gossip membership
/// (who is alive, labels, age) and aggregated reports (capacity and
/// current commitments — real numbers since the reporting wiring).
///
/// Nodes without a report yet are omitted: scheduling against unknown
/// capacity is guessing. The standby loop (#2114) builds the same view.
pub(crate) fn build_cluster_cache(
    members: &[MembershipSnapshot],
    reports: &AggregatedState,
) -> ClusterStateCache {
    let mut cache = ClusterStateCache::new();
    for member in members {
        if member.state != NodeState::Alive {
            continue;
        }
        if !reports.report_is_fresh(&member.node_id) {
            continue;
        }
        let Some(report) = reports.reports.get(&member.node_id) else {
            continue;
        };
        let usage = &report.resource_usage;
        let capability_report = reports.capabilities.get(&member.node_id);
        if usage.cpu_total_millicores == 0 {
            continue; // capacity unset
        }

        // One entry per running instance, so this counts replicas.
        let mut app_replicas = HashMap::new();
        for app in &report.running_apps {
            *app_replicas
                .entry(crate::meat::types::AppId::new(
                    &app.app_name,
                    &app.namespace,
                ))
                .or_default() += 1;
        }

        cache.set_node(SchedulerNodeState {
            node_id: member.node_id.clone(),
            allocatable: Resources {
                cpu_millicores: u64::from(usage.cpu_total_millicores),
                memory_bytes: u64::from(usage.memory_total_mb) * 1024 * 1024,
                gpus: usage.gpu_total,
            },
            // App requests plus what task attempts and reusable executors
            // hold in the same node budget. Apps and jobs share one ledger
            // on the node, so the leader has to see both.
            allocated: Resources {
                cpu_millicores: u64::from(usage.cpu_used_millicores)
                    .saturating_add(report.job_reservations.cpu_millicores),
                memory_bytes: (u64::from(usage.memory_used_mb) * 1024 * 1024)
                    .saturating_add(report.job_reservations.memory_bytes),
                gpus: usage.gpu_used,
            },
            labels: member.labels.clone(),
            ready: reports
                .readiness
                .get(&member.node_id)
                .is_some_and(|report| report.evidence.ready)
                && capability_report.is_none_or(|capability| !capability.egress_degraded),
            // The cordon record sets it: `meat::filter::apply_cordons`.
            cordoned: false,
            capabilities: capability_report
                .map(|capability| capability.capabilities.clone())
                .unwrap_or_default(),
            app_replicas,
            uptime_secs: member.first_seen.elapsed().as_secs(),
            // Nothing reports cached images yet; locality scoring is
            // inert rather than fed guesses.
            cached_images: HashSet::new(),
        });
        cache.record_job_reservations(
            &member.node_id,
            Resources::new(
                report.job_reservations.cpu_millicores,
                report.job_reservations.memory_bytes,
                0,
            ),
        );
        for instance in &report.running_apps {
            cache.record_reported_instance(
                &member.node_id,
                &crate::meat::AppId::new(&instance.app_name, &instance.namespace),
                instance.instance_id,
                Resources::new(
                    u64::from(instance.resource_usage.cpu_millicores),
                    u64::from(instance.resource_usage.memory_mb) * 1024 * 1024,
                    0,
                ),
            );
        }
        for instance in &report.running_apps {
            if instance.health_status == crate::reporting::types::ReportHealthStatus::Healthy {
                cache.record_serving_instance(
                    &member.node_id,
                    &crate::meat::AppId::new(&instance.app_name, &instance.namespace),
                    instance.instance_id,
                );
            }
        }
        for instance in &report.running_apps {
            if let Some(port) = instance.port {
                cache.record_reported_port(
                    &member.node_id,
                    &crate::meat::AppId::new(&instance.app_name, &instance.namespace),
                    port,
                );
            }
        }
        for refusal in &report.capacity_refusals {
            cache.record_capacity_refusal(
                &member.node_id,
                &crate::meat::AppId::new(&refusal.app_name, &refusal.namespace),
                &refusal.ordinals,
            );
        }
    }
    cache
}

/// Ask the agent whether instances it adopted at startup already run `spec`.
/// No answer in time counts as "no", which deploys as before.
async fn adopted_instances_match(
    cmd_tx: &mpsc::Sender<AgentCommand>,
    key: &(String, String),
    spec: &crate::config::app::AppSpec,
    io_timeout: Duration,
) -> bool {
    let ask = async {
        let (response, answer) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(AgentCommand::AdoptedPlacementMatches {
                app_name: key.0.clone(),
                namespace: key.1.clone(),
                spec: Box::new(spec.clone()),
                response,
            })
            .await
            .ok()?;
        answer.await.ok()
    };
    matches!(tokio::time::timeout(io_timeout, ask).await, Ok(Some(true)))
}

/// Recheck convergence after restart without forgetting owned resources.
/// Missing runtime inventory returns an assignment to Pending. A count that
/// differs from the share keeps the version without its share: an `Applied`
/// entry means the last deploy here finished on that version, so the node
/// still runs it, and a halt that kept a healthy replacement leaves one
/// replica too many (#2609). Pending would strand a held assignment, which
/// never deploys over it, and the leftover would never retire (#2610).
pub fn retain_live_assignments(
    applied: &mut AppliedMap,
    statuses: &[crate::bun::agent::InstanceStatus],
) {
    for ((name, namespace), state) in applied {
        let AssignmentState::Applied { fingerprint } = state else {
            continue;
        };
        let expected = serde_json::from_str::<AppSpec>(fingerprint)
            .ok()
            .and_then(|spec| {
                if let Replicas::Fixed(count) = spec.replicas {
                    Some(count)
                } else {
                    None
                }
            });
        let active = active_instances(statuses, name, namespace);
        if expected.is_some_and(|expected| active == expected as usize) {
            continue;
        }
        *state = match expected {
            Some(_) if active > 0 => {
                version_without_share(state).unwrap_or(AssignmentState::Pending)
            }
            _ => AssignmentState::Pending,
        };
    }
}

/// How many of `statuses` are instances of `name` in `namespace` that are
/// starting, running or unhealthy: the ones a deploy would replace.
fn active_instances(
    statuses: &[crate::bun::agent::InstanceStatus],
    name: &str,
    namespace: &str,
) -> usize {
    statuses
        .iter()
        .filter(|instance| {
            instance.app_name == name
                && instance.namespace == namespace
                && matches!(
                    instance.state.as_str(),
                    "pending" | "preparing" | "initialising" | "starting" | "ready" | "not-ready"
                )
        })
        .count()
}

/// Whether the local agent answered that it runs no active instance of
/// `key`. No answer within `io_timeout` counts as "it may run some".
async fn runs_no_instance_of(
    cmd_tx: &mpsc::Sender<AgentCommand>,
    key: &(String, String),
    io_timeout: Duration,
) -> bool {
    let ask = async {
        let (response, answer) = tokio::sync::oneshot::channel();
        cmd_tx.send(AgentCommand::Status { response }).await.ok()?;
        answer.await.ok()
    };
    match tokio::time::timeout(io_timeout, ask).await {
        Ok(Some(statuses)) => active_instances(&statuses, &key.0, &key.1) == 0,
        _ => false,
    }
}

async fn persist_placements(
    path: Option<&std::path::Path>,
    owned: &AppliedMap,
) -> std::io::Result<()> {
    let Some(path) = path else { return Ok(()) };
    let path = path.to_path_buf();
    let owned = owned.clone();
    tokio::task::spawn_blocking(move || crate::cluster::applied::save(&path, &owned))
        .await
        .map_err(std::io::Error::other)?
}

/// One confirmed placement poll: the leader's answer, once its catalogue is
/// published locally.
struct ConsumerPoll {
    leader_url: String,
    assignments: NodeAssignments,
    /// The agent registers services only at committed allocations, so a
    /// placement must wait for its allocation to reach the catalogue.
    requires_allocations: bool,
}

// Discovery must keep progressing while a rollout waits for its terminal event.
#[allow(clippy::too_many_arguments)]
async fn poll_consumer(
    node_name: &str,
    metrics_rx: &watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    directory_rx: &watch::Receiver<crate::mustard::directory::NodeDirectory>,
    raft_to_api_offset: i32,
    service_token: &Option<String>,
    cmd_tx: &mpsc::Sender<AgentCommand>,
    shutdown: &CancellationToken,
    cluster_http: &crate::cluster::ClusterHttp,
    receipt_cursor: &mut usize,
    io_timeout: Duration,
) -> Option<ConsumerPoll> {
    let client = cluster_http.client();
    let leader_url =
        crate::cluster::directory::resolve_leader(metrics_rx, directory_rx, raft_to_api_offset, 0)
            .and_then(|view| view.api_address)
            .map(|address| cluster_http.url(&address.to_string(), ""))?;

    let url = format!("{leader_url}/v1/placements/{node_name}");
    let mut request = client.get(&url);
    if let Some(token) = service_token {
        request = request.bearer_auth(token);
    }
    // The view lease runs from before the request leaves, so it can only
    // end earlier than the leader's own count of this node's silence.
    let requested_at_ns = crate::onion::lease::boot_clock_ns();
    // The deadline covers both headers and body. An incomplete body
    // must not prevent the next placement poll or graceful shutdown.
    let poll = async {
        request
            .send()
            .await?
            .error_for_status()?
            .json::<NodeAssignments>()
            .await
    };
    let polled = tokio::select! {
        _ = shutdown.cancelled() => return None,
        result = tokio::time::timeout(io_timeout, poll) => result,
    };
    let assignments = match polled {
        Ok(Ok(assignments)) => assignments,
        _ => return None,
    };

    // Queue acceptance is not publication. The deadline covers both
    // sending the update and receiving the agent's confirmed result.
    let sync_catalogue = async {
        let (response, reply) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(AgentCommand::SyncClusterConsumer {
                generation: assignments.endpoint_generation,
                catalog: Box::new(assignments.endpoint_catalog.clone()),
                ingress: assignments.ingress.clone(),
                withdrawals: assignments.endpoint_withdrawals.clone(),
                requested_at_ns,
                response,
            })
            .await
            .map_err(|_| crate::bun::BunError::ClusterPublication("agent channel closed".into()))?;
        reply
            .await
            .map_err(|_| crate::bun::BunError::ClusterPublication("agent reply lost".into()))?
    };
    let synchronised = tokio::select! {
        _ = shutdown.cancelled() => return None,
        result = tokio::time::timeout(io_timeout, sync_catalogue) => result,
    };
    let update = match synchronised {
        Ok(Ok(update)) => update,
        Ok(Err(error)) => {
            crate::diag!("orchestrator: {error}");
            return None;
        }
        Err(_) => {
            crate::diag!("orchestrator: cluster discovery publication timed out");
            return None;
        }
    };

    // Rotate bounded batches so a failing receipt cannot starve later generations.
    let receipt_http = cluster_http.clone().with_bearer(service_token.clone());
    let count = update.receipts.len();
    if count > 0 {
        for offset in 0..count.min(16) {
            let generation = update.receipts[(*receipt_cursor + offset) % count];
            let deliver = async {
                super::consumer::acknowledge(&receipt_http, &leader_url, generation)
                    .await
                    .ok()?;
                let (response, reply) = tokio::sync::oneshot::channel();
                cmd_tx
                    .send(AgentCommand::ConfirmConsumerReceipt {
                        generation,
                        response,
                    })
                    .await
                    .ok()?;
                reply.await.ok()?.ok()
            };
            tokio::select! {
                _ = shutdown.cancelled() => return None,
                _ = tokio::time::timeout(Duration::from_secs(1), deliver) => {}
            }
        }
        *receipt_cursor = (*receipt_cursor + count.min(16)) % count;
    }
    if !update.published {
        return None;
    }
    Some(ConsumerPoll {
        leader_url,
        assignments,
        requires_allocations: update.requires_allocations,
    })
}

/// Spawn the per-node placement reconciler.
///
/// Polls the leader's `/v1/placements/{node}` endpoint and converges
/// local instances: deploys apps whose assignment appeared or changed,
/// stops apps whose assignment disappeared. Skips no-op cycles by
/// remembering the last applied assignment per app.
#[allow(clippy::too_many_arguments)]
pub fn spawn_placement_reconciler(
    node_name: String,
    metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    directory_rx: watch::Receiver<crate::mustard::directory::NodeDirectory>,
    // Fallback: API port relative to the raft port (ports are uniform
    // ACROSS nodes only as offsets — single-host clusters, like the
    // tests, give every node its own port block). Used only while the
    // gossip directory has no advertised endpoint for the leader.
    raft_to_api_offset: i32,
    service_token: Option<String>,
    cmd_tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
    cluster_http: crate::cluster::ClusterHttp,
    // Production nodes persist ownership before runtime mutation. `None` is
    // for ephemeral embedded tests and cannot provide restart recovery.
    state_dir: Option<std::path::PathBuf>,
    // The agent's `[runtime] stop_confirmation_timeout_secs`, which bounds
    // how long a retirement may take.
    stop_confirmation_timeout: Duration,
    // Where it records a last snapshot it gave up on (#3367).
    events: Option<Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) -> tokio::task::JoinHandle<()> {
    spawn_placement_reconciler_with_io_timeout(
        node_name,
        metrics_rx,
        directory_rx,
        raft_to_api_offset,
        service_token,
        cmd_tx,
        shutdown,
        cluster_http,
        state_dir,
        RECONCILE_IO_TIMEOUT,
        retire_timeout(RECONCILE_IO_TIMEOUT, stop_confirmation_timeout),
        super::deploy_backoff::DeployBackoff::default(),
        stop_confirmation_timeout,
        events,
    )
}

/// [`spawn_placement_reconciler`] with an explicit deadline for each leader
/// request and agent reply, and for each retirement, so tests of a stalled
/// peer need not wait out the production deadlines. `retire_timeout` is
/// the deadline for an app with no stop hooks of its own; an app's hooks
/// add to it ([`retirement_deadline`]).
#[allow(clippy::too_many_arguments)]
fn spawn_placement_reconciler_with_io_timeout(
    node_name: String,
    metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    directory_rx: watch::Receiver<crate::mustard::directory::NodeDirectory>,
    raft_to_api_offset: i32,
    service_token: Option<String>,
    cmd_tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
    cluster_http: crate::cluster::ClusterHttp,
    state_dir: Option<std::path::PathBuf>,
    io_timeout: Duration,
    retire_timeout: Duration,
    // A deploy that fails (an image whose process exits at once, say)
    // waits before the same specification is tried again, instead of
    // being redeployed on every poll.
    mut backoff: super::deploy_backoff::DeployBackoff,
    stop_confirmation_timeout: Duration,
    events: Option<Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
        // One poll after a pass that blocked says all the missed ones would.
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let checkpoint_path = state_dir
            .as_deref()
            .map(crate::cluster::applied::checkpoint_path);
        let mut applied = loop {
            let loaded = if let Some(path) = checkpoint_path.clone() {
                tokio::task::spawn_blocking(move || crate::cluster::applied::load(&path))
                    .await
                    .map_err(std::io::Error::other)
                    .and_then(|result| result)
            } else {
                Ok(AppliedMap::new())
            };
            match loaded {
                Ok(owned) => break owned,
                Err(error) => {
                    crate::diag!("orchestrator: cannot load placement ownership: {error}")
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(RECONCILE_INTERVAL) => {}
            }
        };
        // The node's standby copies (#2114): what it pulls as a standby, and
        // prunes as either side.
        let mut standby_worker = crate::standby::worker::StandbyWorker::default();
        // The node's move fence (#657), read before the first pass acts:
        // a replica the node gave up must never start again on a poll.
        let mut move_guard = loop {
            let dir = state_dir.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                crate::cluster::move_guard::MoveGuard::load(dir.as_deref())
            })
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or_default();
            match loaded {
                Ok(guard) => {
                    crate::moves::fence::record_problem(&node_name, None, now);
                    break guard.reporting_as(&node_name);
                }
                Err(error) => {
                    // `relish wtf` names the node: until the file reads, it
                    // acts on no placement at all.
                    crate::moves::fence::record_problem(
                        &node_name,
                        Some(crate::moves::fence::FenceProblem::Unreadable),
                        now,
                    );
                    crate::diag!("orchestrator: cannot load the move fence: {error}")
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(RECONCILE_INTERVAL) => {}
            }
        };
        let mut checkpoint_verified = false;
        let mut receipt_cursor = 0usize;
        // Placements already reported as waiting for their allocation, so
        // the wait is logged once rather than every poll.
        let mut awaiting: HashSet<(String, String)> = HashSet::new();
        // Placements a council recovery holds until their volumes are here
        // (#3309), logged once each for the same reason.
        let mut awaiting_volumes: HashSet<(String, String)> = HashSet::new();
        // Protected placements already reported as waiting for their writer
        // lease (#2114), logged once per wait.
        let mut awaiting_lease: HashSet<(String, String)> = HashSet::new();
        let retirer = Retirer {
            node_name: &node_name,
            cmd_tx: &cmd_tx,
            cluster_http: &cluster_http,
            service_token: &service_token,
            checkpoint_path: checkpoint_path.as_deref(),
            shutdown: &shutdown,
            io_timeout,
            retire_timeout,
            stop_confirmation_timeout,
            final_snapshot_budget: FINAL_SNAPSHOT_BUDGET,
            events: events.as_ref(),
        };
        let mut last_snapshots = crate::bun::last_snapshot::LastSnapshots::default();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }

            // Leader's advertised API address, resolved from Raft metrics
            // (voters) or the gossip directory (everyone — this is what
            // lets a node OUTSIDE the council keep converging, H1/CP1).
            // The reporting offset is passed as 0 because only the API
            // address matters here.
            if !checkpoint_verified {
                let inventory = async {
                    let (response, received) = tokio::sync::oneshot::channel();
                    cmd_tx.send(AgentCommand::Status { response }).await.ok()?;
                    received.await.ok()
                };
                let Ok(Some(statuses)) =
                    tokio::time::timeout(Duration::from_secs(5), inventory).await
                else {
                    continue;
                };
                retain_live_assignments(&mut applied, &statuses);
                if let Err(error) = persist_placements(checkpoint_path.as_deref(), &applied).await {
                    crate::diag!("orchestrator: cannot persist recovered ownership: {error}");
                    continue;
                }
                checkpoint_verified = true;
            }

            let Some(ConsumerPoll {
                leader_url,
                mut assignments,
                requires_allocations,
            }) = poll_consumer(
                &node_name,
                &metrics_rx,
                &directory_rx,
                raft_to_api_offset,
                &service_token,
                &cmd_tx,
                &shutdown,
                &cluster_http,
                &mut receipt_cursor,
                io_timeout,
            )
            .await
            else {
                continue;
            };

            let links = crate::cluster::move_guard::VolumeLinks {
                cmd_tx: &cmd_tx,
                cluster_http: &cluster_http,
                service_token: &service_token,
                directory: &directory_rx,
                node_name: &node_name,
                policy: crate::moves::serving::transfer_policy(&node_name),
            };
            // Refuse, before anything stops, a move whose volumes this node
            // can't carry (#657).
            move_guard.vet(&links, &assignments).await;
            // Fence what a move asks this node to give up, durably, before
            // acting on anything, and leave out what the fence covers (#657).
            if let Err(error) = move_guard.admit(&mut assignments).await {
                crate::diag!(
                    "orchestrator: cannot apply the move fence; not acting on this poll: {error}"
                );
                continue;
            }
            // Carry the moves' volumes: import as a target, switch the copy
            // in at activation (or leave the replica out), label the old copy
            // as a source (#657, step 2).
            move_guard.carry_volumes(&links, &mut assignments).await;

            // The standby-protected replicas the council places here, for
            // the writer lease's renewals (#2114). Only a leader's answer
            // places them: a fresh Bun renews and starts nothing protected
            // from its checkpoint alone. Placed before the standby pass, whose
            // calls to the home and the leader can each wait out their timeout.
            crate::moves::writer_lease::book().place(
                &writer_lease_placements(
                    &assignments,
                    crate::moves::writer_lease::standby_protected,
                ),
                crate::onion::lease::boot_clock_ns(),
            );
            // What the snapshot sweep may take: what's placed here, and
            // what has a standby, which it takes only under the writer
            // lease (#3367).
            crate::bun::snapshot_scope::note_placed(
                &node_name,
                snapshot_placements(&assignments, crate::moves::writer_lease::standby_protected),
            );
            // Pull the standby cuts that are due, report the whole ones and
            // prune what the record no longer needs (#2114).
            standby_worker
                .pass(
                    &links,
                    &assignments.standbys,
                    &assignments.standby_standing,
                    &leader_url,
                    io_timeout,
                )
                .await;

            // Placements already gone from this node retire before anything
            // deploys: that costs no availability, and a deploy may take
            // minutes (a lease's cleanup bound can't include them).
            if retirer
                .retire_departed(
                    &mut applied,
                    &mut last_snapshots,
                    &leader_url,
                    &assignments,
                    None,
                )
                .await
                .is_none()
            {
                return;
            }

            let seen = assigned_keys(&assignments);
            // Placements a poll taken during this cycle no longer assigns
            // here. Deploying them from this cycle's older answer could start
            // a volume app on a node the leader has already moved it from.
            let mut withdrawn: HashSet<(String, String)> = HashSet::new();
            // What a poll taken during this cycle hands each app (#3116): an
            // earlier app's deploy can take minutes, and by the time a later
            // app's turn comes the leader may hand it something else. Its
            // rollout step may have moved on, and deploying the older answer
            // would roll it outside the budget.
            let mut refreshed: HashMap<(String, String), (String, bool)> = HashMap::new();
            for assignment in &assignments.apps {
                let key = (assignment.name.clone(), assignment.namespace.clone());
                if withdrawn.contains(&key) {
                    continue;
                }

                let spec = node_share_spec(assignment);
                let fingerprint = serde_json::to_string(&spec).unwrap_or_default();
                if refreshed
                    .get(&key)
                    .is_some_and(|fresh| *fresh != (fingerprint.clone(), assignment.held))
                {
                    continue; // a fresher poll hands it something else; next cycle
                }
                if matches!(applied.get(&key), Some(AssignmentState::Applied { fingerprint: previous }) if previous == &fingerprint)
                {
                    continue; // already converged; don't redeploy
                }
                if assignment.held {
                    // A pending entry with nothing running is a share this
                    // node lost, to a restart or a power-off (#2700).
                    let lost = matches!(applied.get(&key), Some(AssignmentState::Pending))
                        && runs_no_instance_of(&cmd_tx, &key, io_timeout).await;
                    if !held_assignment_applies(applied.get(&key), &spec, lost) {
                        continue; // the rollout hasn't reached this node yet
                    }
                }
                // The leader commits a placement and its service allocation in
                // separate writes, so an answer can place an app whose
                // allocation hasn't committed yet (#309). The agent would refuse
                // to register the service; a later poll carries it.
                if requires_allocations
                    && awaits_allocation(&assignments.endpoint_catalog, assignment)
                {
                    if awaiting.insert(key.clone()) {
                        crate::diag!(
                            "orchestrator: {}/{} is placed here but its service allocation \
                             hasn't committed yet; deploying once it has",
                            key.0,
                            key.1
                        );
                    }
                    continue;
                }
                awaiting.remove(&key);
                // After a council recovery this node may be a new machine
                // under an old name: start the app only on volumes it
                // already has, never on new, empty ones (#3309).
                if assignment.existing_volumes_only {
                    let missing = match move_guard.volumes_dir(&links).await {
                        Some(volumes_dir) => {
                            let assignment = assignment.clone();
                            tokio::task::spawn_blocking(move || {
                                crate::cluster::volume_hold::missing_volumes(
                                    &volumes_dir,
                                    &assignment,
                                )
                            })
                            .await
                            .unwrap_or_else(|error| vec![error.to_string()])
                        }
                        None => vec!["this node's volumes directory".to_string()],
                    };
                    if !missing.is_empty() {
                        if awaiting_volumes.insert(key.clone()) {
                            crate::diag!(
                                "orchestrator: {}/{} is placed here, but the council was \
                                 recovered and this node doesn't hold its volume ({}); not \
                                 starting it on an empty one. Restore it, or `relish stop` it \
                                 and apply it again to start it empty",
                                key.0,
                                key.1,
                                missing.join(", ")
                            );
                        }
                        continue;
                    }
                }
                awaiting_volumes.remove(&key);
                // A standby-protected app starts only under a writer lease
                // the leader granted since this Bun started (#2114). The
                // renewal loop asks within a second of the placement.
                if let Some(reason) = awaits_writer_lease(
                    crate::moves::writer_lease::book(),
                    assignment,
                    crate::moves::writer_lease::standby_protected,
                    crate::onion::lease::boot_clock_ns(),
                ) {
                    if awaiting_lease.insert(key.clone()) {
                        crate::diag!(
                            "orchestrator: {}/{} waits for its writer lease: {reason}",
                            key.0,
                            key.1
                        );
                    }
                    continue;
                }
                awaiting_lease.remove(&key);

                if !backoff.may_attempt(&key, &fingerprint, std::time::Instant::now()) {
                    continue;
                }
                // A restart or self-upgrade between queueing a deploy and
                // recording it applied leaves the entry pending while the
                // adopted instances already run it. Rolling them again would
                // replace every replica for nothing (and surge a second writer
                // onto a volume app's data before #267).
                if adopted_instances_match(&cmd_tx, &key, &spec, io_timeout).await {
                    let mut next = applied.clone();
                    next.insert(key.clone(), AssignmentState::Applied { fingerprint });
                    match persist_placements(checkpoint_path.as_deref(), &next).await {
                        Ok(()) => {
                            applied = next;
                            backoff.clear(&key);
                            crate::diag!(
                                "orchestrator: adopted instances of {}/{} already run their placement; not redeploying",
                                key.0,
                                key.1
                            );
                        }
                        Err(error) => {
                            crate::diag!("orchestrator: cannot record convergence: {error}")
                        }
                    }
                    continue;
                }

                let terminal_timeout = deploy_terminal_timeout(&spec);
                let version = crate::meat::deploy_types::rollout_fingerprint(&spec);
                let mut config = Config::default();
                config.app.insert(assignment.name.clone(), spec);

                // What this node had converged on before: a rollout that
                // rolls back to it is converged on it again.
                let converged_before = applied.get(&key).cloned();
                // The durable intent survives a crash after the agent accepts
                // work but before we can observe its terminal outcome.
                let mut next = applied.clone();
                next.insert(key.clone(), AssignmentState::Pending);
                if let Err(error) = persist_placements(checkpoint_path.as_deref(), &next).await {
                    crate::diag!("orchestrator: cannot record placement ownership: {error}");
                    continue;
                }
                applied = next;
                // Report the pending state before the deploy starts (#3116):
                // a node mid-deploy must not go on naming the version it ran
                // before as converged, or the leader would end a carried
                // rollout step on reports sent while this deploy runs.
                publish_converged(&cmd_tx, &applied);
                let (event_tx, event_rx) = mpsc::channel::<ApplyEvent>(32);
                let deploy = cmd_tx.send(AgentCommand::Deploy {
                    config,
                    events: event_tx,
                });
                let queued = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    result = tokio::time::timeout(io_timeout, deploy) => result,
                };
                if !matches!(queued, Ok(Ok(()))) {
                    continue;
                }
                // The deploy's events drain on their own task, so retiring
                // below can't stall the stream: the agent closes a stream its
                // reader leaves full, and the deploy would then look failed.
                let mut terminal = tokio::spawn(deploy_outcome(event_rx, terminal_timeout));
                let outcome = loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => {
                            terminal.abort();
                            return;
                        }
                        result = &mut terminal => {
                            break result.unwrap_or_else(|error| {
                                Err(DeployWaitError::WatcherLost(error.to_string()))
                            });
                        }
                        _ = tick.tick() => {
                            // The producer can need our own withdrawal receipt before
                            // it can emit the terminal deployment event.
                            let Some(ConsumerPoll { leader_url: fresh_url, assignments: mut fresh, .. }) = poll_consumer(
                                &node_name, &metrics_rx, &directory_rx, raft_to_api_offset,
                                &service_token, &cmd_tx, &shutdown, &cluster_http,
                                &mut receipt_cursor, io_timeout,
                            ).await else {
                                continue;
                            };
                            move_guard.vet(&crate::cluster::move_guard::VolumeLinks {
                                cmd_tx: &cmd_tx,
                                cluster_http: &cluster_http,
                                service_token: &service_token,
                                directory: &directory_rx,
                                node_name: &node_name,
                                policy: crate::moves::serving::transfer_policy(&node_name),
                            }, &fresh).await;
                            if move_guard.admit(&mut fresh).await.is_err() {
                                continue;
                            }
                            // An app the leader has moved on isn't this
                            // node's to snapshot, however long the deploy
                            // runs (#3367).
                            crate::bun::snapshot_scope::note_withdrawn(
                                &node_name,
                                &snapshot_placements(
                                    &fresh,
                                    crate::moves::writer_lease::standby_protected,
                                ),
                            );
                            withdrawn.extend(seen.difference(&assigned_keys(&fresh)).cloned());
                            for app in &fresh.apps {
                                let spec = node_share_spec(app);
                                refreshed.insert(
                                    (app.name.clone(), app.namespace.clone()),
                                    (serde_json::to_string(&spec).unwrap_or_default(), app.held),
                                );
                            }
                            // A retirement must not wait out a deploy of some other app.
                            let retired = retirer
                                .retire_departed(
                                    &mut applied,
                                    &mut last_snapshots,
                                    &fresh_url,
                                    &fresh,
                                    Some(&key),
                                )
                                .await;
                            if retired.is_none() {
                                terminal.abort();
                                return;
                            }
                        }
                    }
                };
                let rolled_back = matches!(
                    &outcome,
                    Err(DeployWaitError::RolloutAborted {
                        rolled_back: true,
                        ..
                    })
                );
                let aborted = matches!(&outcome, Err(DeployWaitError::RolloutAborted { .. }));
                let outcome =
                    rollout_of_a_new_version(outcome, converged_before.as_ref(), &version);
                let kept_version =
                    aborted && !matches!(&outcome, Err(DeployWaitError::RolloutAborted { .. }));
                // A rollback leaves the instances this node had converged on,
                // so it's converged on that again, and reports it. A refused
                // roll of the converged version that halted runs that version
                // too, but maybe not that share: a halt keeps the healthy
                // replacements beside the old instances. Its entry names the
                // version without a share, so the next assignment redeploys
                // and retires any leftover, held or not (#2609).
                let restored = match &converged_before {
                    Some(before @ AssignmentState::Applied { .. }) if rolled_back => {
                        Some(before.clone())
                    }
                    Some(before) if kept_version => version_without_share(before),
                    _ => None,
                };
                if let Some(restored) = restored {
                    let mut next = applied.clone();
                    next.insert(key.clone(), restored);
                    match persist_placements(checkpoint_path.as_deref(), &next).await {
                        Ok(()) => applied = next,
                        Err(error) => {
                            crate::diag!("orchestrator: cannot record the rollback: {error}")
                        }
                    }
                }
                if let Err(DeployWaitError::RolloutAborted { reason, .. }) = &outcome {
                    let report = crate::cluster::rollout::RolloutFailureReport {
                        app_name: key.0.clone(),
                        namespace: key.1.clone(),
                        node: node_name.clone(),
                        fingerprint: version.clone(),
                        reason: reason.clone(),
                    };
                    report_rollout_failure(
                        &cluster_http.client(),
                        &service_token,
                        &leader_url,
                        &report,
                        io_timeout,
                        &shutdown,
                    )
                    .await;
                }
                publish_converged(&cmd_tx, &applied);
                if let Err(error) = outcome {
                    let now = std::time::Instant::now();
                    let deferral = match error {
                        DeployWaitError::CapacityRefused { kind, .. } => {
                            backoff.record_capacity_refusal(&key, &fingerprint, now, kind)
                        }
                        _ => backoff.record_failure(&key, &fingerprint, now),
                    };
                    crate::diag!(
                        "orchestrator: deploy of {}/{} failed (attempt {}), retrying in {}s: {error}",
                        key.0,
                        key.1,
                        deferral.failures,
                        deferral.delay.as_secs()
                    );
                    continue;
                }
                backoff.clear(&key);
                let mut next = applied.clone();
                next.insert(key, AssignmentState::Applied { fingerprint });
                match persist_placements(checkpoint_path.as_deref(), &next).await {
                    Ok(()) => applied = next,
                    Err(error) => crate::diag!("orchestrator: cannot record convergence: {error}"),
                }
                // The leader releases the next node once it hears this.
                publish_converged(&cmd_tx, &applied);
            }

            backoff.retain(|key| seen.contains(key));
            awaiting.retain(|key| seen.contains(key));
            publish_converged(&cmd_tx, &applied);
            report_moves(
                &move_guard,
                &node_name,
                &assignments,
                &cmd_tx,
                &cluster_http,
                &service_token,
                &leader_url,
                io_timeout,
            )
            .await;
        }
    })
}

/// The spec this node runs for `assignment`: its share, under the ordinals
/// the leader gave it. Who manages an app is the council's business, not
/// the node's: a controller claiming it mustn't redeploy it (#1125). Nor
/// does the node need to know which template made it (#1124).
fn node_share_spec(assignment: &NodeAssignment) -> AppSpec {
    let mut spec = assignment.spec.clone();
    spec.replicas = Replicas::Fixed(assignment.ordinals.len() as u32);
    spec.ordinals = Some(assignment.ordinals.clone());
    spec.owner = None;
    spec.provenance = None;
    // A node starts a standby-protected replica under the writer lease
    // (#2114), so its share says the app is protected; the window is the
    // leader's, so changing it redeploys nothing.
    spec.standby = crate::standby::StandbySpec::protection_marker(spec.standby.as_ref());
    spec.clear_resilience_goals();
    spec
}

/// Tell the leader what this node has done about its moves (#657), from
/// what its runtime runs once the pass has acted. A lost report is sent
/// again on the next pass.
#[allow(clippy::too_many_arguments)]
async fn report_moves(
    guard: &crate::cluster::move_guard::MoveGuard,
    node_name: &str,
    assignments: &NodeAssignments,
    cmd_tx: &mpsc::Sender<AgentCommand>,
    cluster_http: &crate::cluster::ClusterHttp,
    service_token: &Option<String>,
    leader_url: &str,
    io_timeout: Duration,
) {
    if assignments.moves.is_empty() {
        return;
    }
    let inventory = async {
        let (response, received) = tokio::sync::oneshot::channel();
        cmd_tx.send(AgentCommand::Status { response }).await.ok()?;
        received.await.ok()
    };
    let Ok(Some(statuses)) = tokio::time::timeout(io_timeout, inventory).await else {
        return;
    };
    let reports = guard.reports(node_name, assignments, &statuses);
    if reports.is_empty() {
        return;
    }
    let body = crate::moves::node::NodeReports {
        node: node_name.to_string(),
        reports,
    };
    let mut request = cluster_http
        .client()
        .post(format!("{leader_url}/v1/moves/report"))
        .json(&body);
    if let Some(token) = service_token {
        request = request.bearer_auth(token);
    }
    match tokio::time::timeout(io_timeout, request.send()).await {
        Ok(Ok(response)) if response.status().is_success() => {}
        Ok(Ok(response)) => crate::diag!(
            "orchestrator: the leader refused this node's move reports: {}",
            response.status()
        ),
        _ => crate::diag!("orchestrator: could not send this node's move reports to the leader"),
    }
}

/// Whether a held assignment (#692) may deploy here: when this node runs
/// nothing of the app yet, or runs the very version the leader holds it on
/// and only the replica count or ordinals changed. Anything else (a deploy
/// in flight or halted, a newer version) stays as it is until the rollout
/// reaches this node.
///
/// `lost` says the entry is pending and the agent runs no instance of the
/// app: the node lost its share, to a restart or a power-off, and runs
/// nothing a held deploy would replace. That is a first placement again.
/// Without it, an app whose rollout failed stayed down on that node until
/// someone ran `relish rollback` (#2700).
fn held_assignment_applies(state: Option<&AssignmentState>, held: &AppSpec, lost: bool) -> bool {
    state.is_none()
        || (lost && matches!(state, Some(AssignmentState::Pending)))
        || converged_on_version(state, &crate::meat::deploy_types::rollout_fingerprint(held))
}

/// Whether `state` says this node finished deploying the version whose
/// [`rollout_fingerprint`](crate::meat::deploy_types::rollout_fingerprint)
/// is `version`, at whatever share.
fn converged_on_version(state: Option<&AssignmentState>, version: &str) -> bool {
    matches!(state, Some(AssignmentState::Applied { fingerprint })
        if serde_json::from_str::<AppSpec>(fingerprint)
            .is_ok_and(|ran| crate::meat::deploy_types::rollout_fingerprint(&ran) == version))
}

/// `state`'s version with its share set aside: the entry for a node that
/// runs that version at a share the reconciler can't name, after a halt
/// kept replacements beside the old instances (#2609).
///
/// An assignment always names its ordinals, so it never matches this entry
/// and deploys again. `held_assignment_applies` and the convergence report
/// read only the version, so a held assignment still deploys and the node
/// still reports the version it runs.
fn version_without_share(state: &AssignmentState) -> Option<AssignmentState> {
    let AssignmentState::Applied { fingerprint } = state else {
        return None;
    };
    let mut spec = serde_json::from_str::<AppSpec>(fingerprint).ok()?;
    spec.ordinals = None;
    Some(AssignmentState::Applied {
        fingerprint: serde_json::to_string(&spec).ok()?,
    })
}

/// A deploy's outcome with a roll of the version this node had already
/// converged on (`converged_before`), aborted because the node had no room,
/// turned back into that capacity refusal (#2609).
///
/// A share that grows, on a node whose replicas can't take it in place,
/// redeploys the version they already run. If the node can't fit the roll,
/// it keeps what it ran: the version didn't fail, and the leader mustn't
/// mark the app `RolloutFailed` and say it rolled back. The refusal is the
/// outcome: the leader moves the replica that didn't fit, and the app reads
/// "unschedulable: placed N of M replicas" if no node has room.
///
/// Any other abort stays a rollout failure, even of the converged version.
/// A version that starts crash-looping can't be taken in place either, and
/// its roll's failed health check is real news: without the mark, the
/// leader would keep handing the broken version to empty nodes.
fn rollout_of_a_new_version(
    outcome: Result<(), DeployWaitError>,
    converged_before: Option<&AssignmentState>,
    version: &str,
) -> Result<(), DeployWaitError> {
    match outcome {
        Err(DeployWaitError::RolloutAborted {
            cause: Some(cause), ..
        }) if matches!(*cause, DeployWaitError::CapacityRefused { .. })
            && converged_on_version(converged_before, version) =>
        {
            Err(*cause)
        }
        other => other,
    }
}

/// The app versions `applied` says this node finished deploying, for the
/// state report the leader reads rollout progress from (#692).
fn converged_rollouts(applied: &AppliedMap) -> Vec<crate::reporting::types::RolloutReport> {
    applied
        .iter()
        .filter_map(|((name, namespace), state)| {
            let AssignmentState::Applied { fingerprint } = state else {
                return None;
            };
            let spec = serde_json::from_str::<AppSpec>(fingerprint).ok()?;
            Some(crate::reporting::types::RolloutReport {
                app_name: name.clone(),
                namespace: namespace.clone(),
                fingerprint: crate::meat::deploy_types::rollout_fingerprint(&spec),
            })
        })
        .collect()
}

/// Tell the agent which versions this node has converged on. A full
/// command queue only delays it to the next tick.
fn publish_converged(cmd_tx: &mpsc::Sender<AgentCommand>, applied: &AppliedMap) {
    let _ = cmd_tx.try_send(AgentCommand::RecordConvergedRollouts {
        rollouts: converged_rollouts(applied),
    });
}

/// Tell the leader this node's rollout of an app failed, so it marks the
/// spec `RolloutFailed` and stops releasing it (#692, D11-B). A lost report
/// costs only time: the reconciler backs off and the next failure reports
/// again.
async fn report_rollout_failure(
    client: &reqwest::Client,
    service_token: &Option<String>,
    leader_url: &str,
    report: &crate::cluster::rollout::RolloutFailureReport,
    io_timeout: Duration,
    shutdown: &CancellationToken,
) {
    let mut request = client
        .post(format!("{leader_url}/v1/rollouts/failed"))
        .json(report);
    if let Some(token) = service_token {
        request = request.bearer_auth(token);
    }
    let sent = tokio::select! {
        _ = shutdown.cancelled() => return,
        result = tokio::time::timeout(io_timeout, request.send()) => result,
    };
    match sent {
        Ok(Ok(response)) if response.status().is_success() => crate::diag!(
            "orchestrator: rollout of {}/{} failed here; the leader holds the app on its previous spec",
            report.namespace,
            report.app_name
        ),
        Ok(Ok(response)) => crate::diag!(
            "orchestrator: the leader refused the rollout failure of {}/{}: {}",
            report.namespace,
            report.app_name,
            response.status()
        ),
        _ => crate::diag!(
            "orchestrator: could not report the rollout failure of {}/{} to the leader",
            report.namespace,
            report.app_name
        ),
    }
}

/// Whether `assignment` declares a port that `catalog` doesn't allocate yet,
/// at that port. The agent registers a clustered service only at its
/// committed allocation, so deploying before it arrives can only fail.
fn awaits_allocation(
    catalog: &crate::onion::catalog::EndpointCatalog,
    assignment: &NodeAssignment,
) -> bool {
    let Some(port) = assignment.spec.port else {
        return false;
    };
    let service = crate::onion::service_id::ServiceId::new(&assignment.namespace, &assignment.name);
    catalog
        .resolve(&service)
        .is_none_or(|allocation| allocation.port != port)
}

/// Every standby-protected replica `assignments` places on this node, at
/// its ownership epoch: what this node renews writer leases for (#2114).
fn writer_lease_placements(
    assignments: &NodeAssignments,
    protected: impl Fn(&AppSpec) -> bool,
) -> std::collections::BTreeMap<crate::moves::Replica, u64> {
    let mut placed = std::collections::BTreeMap::new();
    for assignment in assignments.apps.iter().filter(|app| protected(&app.spec)) {
        let app = crate::meat::types::AppId::new(&assignment.name, &assignment.namespace);
        for ordinal in &assignment.ordinals {
            let replica = crate::moves::Replica {
                app: app.clone(),
                ordinal: *ordinal,
            };
            let epoch = crate::moves::node::granted_epoch(&assignments.epochs, &replica);
            placed.insert(replica, epoch);
        }
    }
    placed
}

/// The apps `assignments` places on this node, each marked with whether
/// it has a standby (`protected`), for the snapshot sweep (#3367).
fn snapshot_placements(
    assignments: &NodeAssignments,
    protected: impl Fn(&AppSpec) -> bool,
) -> crate::bun::snapshot_scope::PlacedApps {
    use crate::bun::snapshot_scope::{PlacedApps, Protection};
    let mut placed = PlacedApps::default();
    for assignment in &assignments.apps {
        let protection = if protected(&assignment.spec) {
            Protection::Standby
        } else {
            Protection::Plain
        };
        placed.insert(
            crate::meat::types::AppId::new(&assignment.name, &assignment.namespace),
            protection,
        );
    }
    placed
}

/// Why `assignment` can't deploy yet, if it's standby-protected and a
/// replica of it has no writer lease to start under (#2114).
fn awaits_writer_lease(
    book: &crate::moves::writer_lease::LeaseBook,
    assignment: &NodeAssignment,
    protected: impl Fn(&AppSpec) -> bool,
    now_ns: u64,
) -> Option<String> {
    if !protected(&assignment.spec) {
        return None;
    }
    let app = crate::meat::types::AppId::new(&assignment.name, &assignment.namespace);
    assignment.ordinals.iter().find_map(|ordinal| {
        let replica = crate::moves::Replica {
            app: app.clone(),
            ordinal: *ordinal,
        };
        book.start_lease(&replica, now_ns)
            .err()
            .map(|refusal| refusal.to_string())
    })
}

/// The (name, namespace) of every app `assignments` places on this node.
fn assigned_keys(assignments: &NodeAssignments) -> HashSet<(String, String)> {
    assignments
        .apps
        .iter()
        .map(|assignment| (assignment.name.clone(), assignment.namespace.clone()))
        .collect()
}

/// How long one pass of the reconciler waits for the last snapshots of the
/// apps that stopped (#3367), all of them together. A Btrfs snapshot takes
/// milliseconds once the volume's dirty pages are written out; a disk that
/// needs longer than this mustn't hold up the node's other apps, and a forced
/// drain can stop many on the same disk at once.
const FINAL_SNAPSHOT_BUDGET: Duration = Duration::from_secs(60);

/// Where a stopped app's last snapshot stands after one look at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastSnapshotStep {
    /// Taken, given up on, or not owed: the node may forget the app.
    Settled,
    /// The node keeps the app and looks again later.
    Unsettled,
}

/// What one node's placement reconciler needs to retire the placements that
/// have left the node. It only borrows the reconciler's own values.
struct Retirer<'a> {
    node_name: &'a str,
    cmd_tx: &'a mpsc::Sender<AgentCommand>,
    cluster_http: &'a crate::cluster::ClusterHttp,
    service_token: &'a Option<String>,
    checkpoint_path: Option<&'a std::path::Path>,
    shutdown: &'a CancellationToken,
    io_timeout: Duration,
    /// The deadline for retiring an app with no stop hooks of its own.
    retire_timeout: Duration,
    /// The runtime's stop confirmation timeout, which a sidecar's stop
    /// adds to the deadline.
    stop_confirmation_timeout: Duration,
    /// How long one pass waits for last snapshots, all apps together.
    final_snapshot_budget: Duration,
    /// Where it records a last snapshot it gave up on (#3367).
    events: Option<&'a Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
}

impl Retirer<'_> {
    /// Retire every placement this node owns that `assignments` no longer
    /// lists, and every lease retirement the leader asks of this node, then
    /// acknowledge each confirmed lease retirement to the leader.
    ///
    /// `busy` names a placement whose deploy is still in flight. It waits
    /// for a later cycle, so no app ever has a deploy and a retirement
    /// outstanding at once. Returns `None` if shutdown interrupted it.
    async fn retire_departed(
        &self,
        applied: &mut AppliedMap,
        last_snapshots: &mut crate::bun::last_snapshot::LastSnapshots,
        leader_url: &str,
        assignments: &NodeAssignments,
        busy: Option<&(String, String)>,
    ) -> Option<()> {
        let seen = assigned_keys(assignments);
        // The leader retains owners across rescheduling and local journal
        // loss. Its instructions therefore supplement our local inventory.
        let id = |key: &(String, String)| crate::meat::types::AppId::new(&key.0, &key.1);
        for key in &seen {
            last_snapshots.forget(&id(key));
        }
        // One that has stopped and waits to be snapshotted isn't stopped
        // again meanwhile.
        let mut removed: BTreeMap<_, Vec<LeaseRetirement>> = applied
            .keys()
            .filter(|key| !seen.contains(*key) && Some(*key) != busy)
            .filter(|key| !last_snapshots.waits(&id(key)))
            .map(|key| (key.clone(), Vec::new()))
            .collect();
        for retirement in &assignments.retirements {
            let app = &retirement.placement.app_id;
            let key = (app.name.clone(), app.namespace.clone());
            if retirement.placement.node_id.0 != self.node_name || seen.contains(&key) {
                crate::diag!("orchestrator: refusing conflicting retirement instruction");
                continue;
            }
            if Some(&key) != busy {
                removed.entry(key).or_default().push(retirement.clone());
            }
        }
        // The app's own stop hooks lengthen its stop (#1309). Read now,
        // since the results below update `applied` as they arrive.
        let removed: Vec<_> = removed
            .into_iter()
            .map(|(key, confirmations)| {
                let deadline = retirement_deadline(
                    self.retire_timeout,
                    applied.get(&key),
                    self.stop_confirmation_timeout,
                );
                (key, confirmations, deadline)
            })
            .collect();
        // Retirements run side by side: each may wait out a stubborn
        // workload's stop grace, and one must not hold up the rest.
        // Each future owns its inputs: a spawned task can't hold futures
        // that borrow from a closure's arguments.
        let mut retirements = futures_util::stream::iter(removed.into_iter().map(
            |((name, namespace), confirmations, retire_timeout)| {
                let cmd_tx = self.cmd_tx.clone();
                async move {
                    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                    // Queueing and acknowledgement share one deadline. An unknown
                    // outcome keeps ownership and lets other owners progress.
                    let retire = async {
                        let command = if confirmations.is_empty() {
                            AgentCommand::Retire {
                                app_name: name.clone(),
                                namespace: namespace.clone(),
                                response: response_tx,
                            }
                        } else {
                            AgentCommand::RetireTestResources {
                                app_name: name.clone(),
                                namespace: namespace.clone(),
                                response: response_tx,
                            }
                        };
                        cmd_tx
                            .send(command)
                            .await
                            .map_err(|_| "agent command channel closed")?;
                        response_rx
                            .await
                            .map_err(|_| "agent dropped retirement response")
                    };
                    let retired = tokio::time::timeout(retire_timeout, retire).await;
                    (name, namespace, confirmations, retire_timeout, retired)
                }
            },
        ))
        .buffer_unordered(MAX_CONCURRENT_RETIREMENTS);
        let mut budget = self.final_snapshot_budget;
        loop {
            let next = tokio::select! {
                _ = self.shutdown.cancelled() => return None,
                next = retirements.next() => next,
            };
            let Some((name, namespace, confirmations, retire_timeout, retired)) = next else {
                return Some(());
            };
            let key = (name, namespace);
            match retired {
                Ok(Ok(Ok(()))) => {
                    // Before the checkpoint forgets the app: a Bun that
                    // restarts here still owns it, retires it again and
                    // comes back to this. A test lease's resources go with
                    // the lease, so they leave nothing to keep.
                    if confirmations.is_empty()
                        && self
                            .final_snapshot(leader_url, &id(&key), last_snapshots, &mut budget)
                            .await?
                            == LastSnapshotStep::Unsettled
                    {
                        forget_convergence(applied, key, self.checkpoint_path).await;
                        continue;
                    }
                    let mut next = applied.clone();
                    next.remove(&key);
                    if let Err(error) = persist_placements(self.checkpoint_path, &next).await {
                        crate::diag!("orchestrator: cannot record retirement: {error}");
                        continue;
                    }
                    *applied = next;
                    for confirmation in confirmations {
                        self.acknowledge(leader_url, &confirmation).await?;
                    }
                }
                Ok(Ok(Err(e))) => {
                    crate::diag!(
                        "orchestrator: retirement of {}/{} failed, will retry: {e}",
                        key.0,
                        key.1
                    );
                    forget_convergence(applied, key, self.checkpoint_path).await;
                }
                Ok(Err(error)) => {
                    crate::diag!(
                        "orchestrator: retirement of {}/{}: {error}; will retry",
                        key.0,
                        key.1
                    );
                    forget_convergence(applied, key, self.checkpoint_path).await;
                }
                Err(_) => {
                    crate::diag!(
                        "orchestrator: retirement of {}/{} exceeded {retire_timeout:?}; ownership retained",
                        key.0,
                        key.1
                    );
                    forget_convergence(applied, key, self.checkpoint_path).await;
                }
            }
        }
    }

    /// Take the last snapshot of an app whose replica has just stopped here,
    /// if it was stopped in place (#3367): what it wrote since the sweep
    /// before is on no other disk. The leader's own record says why it left
    /// ([`last_snapshot`](crate::bun::snapshot_scope::last_snapshot)), and is
    /// asked before every try. Nothing to do on a node with no snapshot
    /// schedule, or for an app with no volume here. The wait comes out of
    /// `budget`, the pass's; with none left, a snapshot is still started, and
    /// looked at again on a later pass. Returns `None` if shutdown
    /// interrupted it.
    async fn final_snapshot(
        &self,
        leader_url: &str,
        app: &crate::meat::types::AppId,
        last_snapshots: &mut crate::bun::last_snapshot::LastSnapshots,
        budget: &mut Duration,
    ) -> Option<LastSnapshotStep> {
        use crate::bun::last_snapshot::Attempt;
        use crate::bun::snapshot_scope::LastSnapshot;
        let Some(snapshots) = crate::bun::last_snapshot::final_snapshots(self.node_name) else {
            return Some(LastSnapshotStep::Settled);
        };
        if !snapshots.has_volumes(app).await {
            last_snapshots.forget(app);
            return Some(LastSnapshotStep::Settled);
        }
        let apps = match self.desired_apps(leader_url).await? {
            Ok(apps) => apps,
            Err(error) => {
                crate::diag!(
                    "orchestrator: {app} has stopped, but the leader can't say yet whether it \
                     needs a last snapshot; will ask again: {error}"
                );
                return Some(LastSnapshotStep::Unsettled);
            }
        };
        match crate::bun::snapshot_scope::last_snapshot(&apps, self.node_name, app) {
            LastSnapshot::NotDue => {
                last_snapshots.forget(app);
                return Some(LastSnapshotStep::Settled);
            }
            LastSnapshot::AfterMove => {
                if last_snapshots.hold(&snapshots, app) {
                    crate::diag!(
                        "orchestrator: {app} has stopped here for a move; it leaves a last \
                         snapshot only if the move is cancelled and the app stays stopped"
                    );
                }
                return Some(LastSnapshotStep::Unsettled);
            }
            LastSnapshot::Due => {}
        }
        let began = tokio::time::Instant::now();
        let attempt = tokio::select! {
            _ = self.shutdown.cancelled() => return None,
            attempt = last_snapshots.attempt(&snapshots, app, *budget) => attempt,
        };
        *budget = budget.saturating_sub(began.elapsed());
        match attempt {
            Attempt::Done => Some(LastSnapshotStep::Settled),
            Attempt::Again(error) => {
                crate::diag!(
                    "orchestrator: the last snapshot of {app} failed, will retry: {error}"
                );
                Some(LastSnapshotStep::Unsettled)
            }
            Attempt::GaveUp(error) => {
                self.record_failed_last_snapshot(app, &error).await;
                Some(LastSnapshotStep::Settled)
            }
        }
    }

    /// The leader's desired apps, or why there's no answer. Returns `None`
    /// if shutdown interrupted it.
    async fn desired_apps(
        &self,
        leader_url: &str,
    ) -> Option<Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, String>> {
        let mut request = self
            .cluster_http
            .client()
            .get(format!("{leader_url}/v1/diagnostics/apps"));
        if let Some(token) = self.service_token {
            request = request.bearer_auth(token);
        }
        let answer = async {
            request
                .send()
                .await?
                .error_for_status()?
                .json::<Vec<crate::bun::diagnostics::DesiredAppEvidence>>()
                .await
        };
        let answered = tokio::select! {
            _ = self.shutdown.cancelled() => return None,
            answered = tokio::time::timeout(self.io_timeout, answer) => answered,
        };
        Some(match answered {
            Ok(Ok(apps)) => Ok(apps),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("the leader didn't answer in time".to_string()),
        })
    }

    /// Say that `app` stopped here and its last snapshot can't be taken: an
    /// event, which `relish wtf` turns into a warning.
    async fn record_failed_last_snapshot(&self, app: &crate::meat::types::AppId, error: &str) {
        let tries = crate::bun::last_snapshot::LAST_SNAPSHOT_TRIES;
        let message = format!(
            "{app} stopped on {}, and its last snapshot failed {tries} times: {error}",
            self.node_name
        );
        crate::diag!("orchestrator: {message}");
        let Some(events) = self.events else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        events.write().await.record_with_details(
            now,
            crate::bun::events::EventKind::Stop,
            crate::bun::events::EventSeverity::Warning,
            Some(app.name.clone()),
            Some(app.namespace.clone()),
            Some(self.node_name.to_string()),
            message,
            BTreeMap::from([
                (
                    crate::bun::last_snapshot::EVENT_DETAIL.to_string(),
                    "failed".to_string(),
                ),
                ("error".to_string(), error.to_string()),
                ("tries".to_string(), tries.to_string()),
            ]),
        );
    }

    /// Tell the leader this node has confirmed one lease retirement. A lost
    /// acknowledgement only means the leader asks again. Returns `None` if
    /// shutdown interrupted it.
    async fn acknowledge(&self, leader_url: &str, confirmation: &LeaseRetirement) -> Option<()> {
        let mut request = self
            .cluster_http
            .client()
            .post(format!("{leader_url}/v1/test/leases/retired"))
            .json(confirmation);
        if let Some(token) = self.service_token {
            request = request.bearer_auth(token);
        }
        let acknowledged = tokio::select! {
            _ = self.shutdown.cancelled() => return None,
            result = tokio::time::timeout(self.io_timeout, request.send()) => result,
        };
        if !matches!(acknowledged, Ok(Ok(ref response)) if response.status() == reqwest::StatusCode::NO_CONTENT)
        {
            crate::diag!(
                "orchestrator: lease retirement acknowledgement failed; leader retains ownership"
            );
        }
        Some(())
    }
}

/// Keep ownership of a workload whose retirement did not finish, but stop
/// calling it converged.
///
/// A retirement that fails part-way has usually stopped the replicas already
/// (the address release is what waits on other nodes). If the leader then
/// hands the same assignment back, as it does when a node it briefly gave up
/// on reports again, an `Applied` fingerprint would match and the stopped
/// replicas would never be started. `Pending` still retires the workload if
/// the assignment stays gone, and deploys it if the assignment returns.
async fn forget_convergence(
    applied: &mut AppliedMap,
    key: (String, String),
    checkpoint_path: Option<&std::path::Path>,
) {
    let Some(state) = applied.get_mut(&key) else {
        return;
    };
    if matches!(state, AssignmentState::Pending) {
        return;
    }
    *state = AssignmentState::Pending;
    // The in-memory state already drives this process; a failed write only
    // means a restart re-derives convergence from the runtime inventory.
    if let Err(error) = persist_placements(checkpoint_path, applied).await {
        crate::diag!("orchestrator: cannot record unfinished retirement: {error}");
    }
}

/// The least the reconciler waits for a deploy's terminal event before giving
/// up on this tick (M14). Without a bound, a deploy that stalls (a stuck image
/// pull, a hung runtime holding the event sender) would block the reconcile
/// tick forever: the node would stop polling the leader, never converge other
/// apps, and silently drop out of reconciliation while still alive. On timeout
/// the placement is treated as not-yet-applied and retried next tick.
const DEPLOY_TERMINAL_TIMEOUT: Duration = Duration::from_secs(300);

/// How long the reconciler waits for a deploy of `spec` (this node's share)
/// to finish: [`DEPLOY_TERMINAL_TIMEOUT`] for image pulls and the like, plus
/// a health wait, a drain and the stop hooks for every replica, twice over, since an aborted
/// rollout restores the previous spec at the same pace (#692). A fixed five
/// minutes gave up on a ten-replica share with a one-minute health timeout
/// while it was still rolling. Each replacement may also wait up to a
/// claim's patience for job work to give back its room (#2699).
fn deploy_terminal_timeout(spec: &AppSpec) -> Duration {
    let config = crate::meat::deploy_types::DeployConfig::for_app(spec);
    let share = spec.replica_ordinals().len() as u32;
    // An old replica's own stop hooks (#1121) come on top of its drain.
    let stop = crate::grill::stop::StopPolicy::from_app(spec).map_or(Duration::ZERO, |stop| {
        let pre_stop = stop
            .pre_stop
            .map_or(Duration::ZERO, |pre_stop| pre_stop.timeout);
        stop.grace.unwrap_or_default().saturating_add(pre_stop)
    });
    let per_replica = crate::meat::deploy_types::DeployConfig::health_wait(spec)
        .saturating_add(config.drain_timeout)
        .saturating_add(stop)
        .saturating_add(crate::bun::execution_budget::CLAIM_PATIENCE);
    DEPLOY_TERMINAL_TIMEOUT.saturating_add(per_replica.saturating_mul(share.saturating_mul(2)))
}

/// Why a deploy the reconciler handed to the agent did not converge.
#[derive(Debug, thiserror::Error)]
enum DeployWaitError {
    /// The agent reported the deploy failed, with its reason.
    #[error("{0}")]
    Failed(String),
    /// The node had no room for the app, with the agent's reason, and
    /// whether its job work is making room. Retried sooner than other
    /// failures (#1967).
    #[error("{message}")]
    CapacityRefused {
        kind: crate::bun::execution_budget::CapacityRefusalKind,
        message: String,
    },
    /// The agent dropped the event stream without a terminal event.
    #[error("the agent closed the deploy's event stream without an outcome")]
    Closed,
    /// No terminal event arrived in time.
    #[error("the deploy did not reach a terminal event within {}s", .0.as_secs())]
    TimedOut(Duration),
    /// The task reading the event stream ended without an outcome.
    #[error("the deploy's event reader ended without an outcome: {0}")]
    WatcherLost(String),
    /// A rollout over running instances failed and was cleaned up:
    /// `rolled_back` when every instance runs the previous version again.
    /// `cause` is the error that stopped it, when the node sent one first.
    #[error("{reason}")]
    RolloutAborted {
        rolled_back: bool,
        reason: String,
        cause: Option<Box<DeployWaitError>>,
    },
}

/// The kind of capacity refusal a deploy stream's error status names, if
/// it names one.
fn capacity_refusal_kind(status: u16) -> Option<crate::bun::execution_budget::CapacityRefusalKind> {
    use crate::bun::execution_budget::CapacityRefusalKind;
    match status {
        crate::bun::CAPACITY_YIELDING_STATUS => Some(CapacityRefusalKind::Yielding),
        crate::bun::CAPACITY_FULL_STATUS => Some(CapacityRefusalKind::Full),
        _ => None,
    }
}

/// Drain a deploy's event stream until it reaches `Complete` within `timeout`.
///
/// Every error leaves the placement unapplied, so the caller retries it next
/// tick. `Failed` carries the agent's own message, so the caller can say why.
///
/// After an error the stream is read to its end: a rollout reports its
/// abort (and whether it rolled back) after the error that caused it.
async fn deploy_outcome(
    mut events: mpsc::Receiver<ApplyEvent>,
    timeout: Duration,
) -> Result<(), DeployWaitError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut failure: Option<DeployWaitError> = None;
    loop {
        let event = match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => return Err(failure.unwrap_or(DeployWaitError::Closed)),
            Err(_) => return Err(failure.unwrap_or(DeployWaitError::TimedOut(timeout))),
        };
        match event {
            ApplyEvent::Complete { .. } if failure.is_none() => return Ok(()),
            ApplyEvent::RolloutAborted {
                rolled_back,
                reason,
                ..
            } => {
                // The abort says what happened to the instances; the first
                // error says why. The leader's mark needs both (#1111).
                let cause = failure.take().filter(|cause| {
                    matches!(
                        cause,
                        DeployWaitError::Failed(_) | DeployWaitError::CapacityRefused { .. }
                    )
                });
                let reason = match &cause {
                    Some(cause) => format!("{cause}; {reason}"),
                    None => reason,
                };
                failure = Some(DeployWaitError::RolloutAborted {
                    rolled_back,
                    reason,
                    cause: cause.map(Box::new),
                });
            }
            ApplyEvent::Error {
                message,
                status: Some(status),
            } if failure.is_none() && capacity_refusal_kind(status).is_some() => {
                failure = capacity_refusal_kind(status)
                    .map(|kind| DeployWaitError::CapacityRefused { kind, message });
            }
            ApplyEvent::Error { message, .. } if failure.is_none() => {
                failure = Some(DeployWaitError::Failed(message));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2114: a node's share says the app is standby-protected (its replica
    /// starts under the writer lease), so declaring or removing a standby
    /// redeploys it once; changing the window redeploys nothing.
    #[test]
    fn a_nodes_share_says_the_app_is_protected_but_not_its_window() {
        let spec: AppSpec = toml::from_str(
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
        )
        .unwrap();
        let mut plain = spec.clone();
        plain.standby = None;
        let share = |spec: &AppSpec| {
            node_share_spec(&NodeAssignment {
                name: "db".into(),
                namespace: "default".into(),
                ordinals: vec![0],
                spec: spec.clone(),
                held: false,
                existing_volumes_only: false,
            })
        };
        assert_ne!(share(&spec), share(&plain));
        assert_eq!(
            share(&spec).standby,
            crate::standby::StandbySpec::protection_marker(spec.standby.as_ref())
        );
        let mut wider = spec.clone();
        wider.standby = Some(crate::standby::StandbySpec {
            max_loss: "2h".parse().unwrap(),
            failover: crate::standby::spec::FailoverMode::Auto,
        });
        assert_eq!(share(&spec), share(&wider));
        assert_eq!(share(&plain).standby, None);
    }
    use crate::reporting::types::{ResourceUsage, StateReport};
    use std::collections::HashMap;
    use std::time::{Instant, SystemTime};

    fn withdrawals_owed_by(
        consumers: &[&str],
        generations: u64,
    ) -> crate::onion::withdrawal::EndpointWithdrawals {
        use crate::onion::withdrawal::{EndpointWithdrawal, EndpointWithdrawals};
        EndpointWithdrawals {
            generation: generations + 1,
            pending: (1..=generations)
                .map(|generation| {
                    (
                        generation,
                        EndpointWithdrawal {
                            services: Default::default(),
                            consumers: consumers.iter().map(|c| c.to_string()).collect(),
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn withdrawal_ledger_gauge_exports_the_leader_reading() {
        let gauge = WithdrawalLedgerGauge::default();
        gauge.record(&withdrawals_owed_by(&["lost"], 512));
        assert_eq!(
            gauge.samples(),
            [
                ("discovery_withdrawal_ledger_occupancy_ratio", 0.5),
                ("discovery_withdrawal_pending_generations", 512.0),
            ]
        );
        gauge.clear();
        assert_eq!(gauge.samples()[0].1, 0.0);
    }

    #[test]
    fn withdrawal_backlog_is_quiet_below_three_quarters() {
        let withdrawals = withdrawals_owed_by(&["lost"], 700);
        assert!(withdrawal_backlog_warning(&withdrawals, &HashSet::new()).is_none());
    }

    #[test]
    fn withdrawal_backlog_names_the_node_that_owes_receipts() {
        let mut withdrawals = withdrawals_owed_by(&["lost", "worker"], 800);
        for withdrawal in withdrawals.pending.values_mut().skip(10) {
            withdrawal.consumers.remove("worker");
        }
        let warning = withdrawal_backlog_warning(&withdrawals, &HashSet::from(["worker"])).unwrap();
        assert!(warning.contains("78% full"), "{warning}");
        assert!(
            warning.contains("lost (800 generations, not alive), worker (10 generations, alive)"),
            "{warning}"
        );
        assert!(warning.contains("relish decommission-node"), "{warning}");
        // Retiring the node starts a standby-protected app of its empty.
        assert!(
            warning.contains("[standby] starts empty then: see what `relish wtf` says first"),
            "{warning}"
        );
    }

    /// #3448: a pass that blocked for a while is followed by one poll at
    /// once and then the usual interval, not by every poll it missed.
    #[tokio::test]
    async fn a_blocked_pass_is_not_followed_by_a_burst_of_polls() {
        let leader = ScriptedLeader::serve(NodeAssignments::default()).await;
        let root = tempfile::tempdir().unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let (_, metrics_rx) = watch::channel(openraft::RaftMetrics::new_initial(1));
        let (_, directory_rx) = watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: leader.address,
                reporting_address: leader.address,
            }),
            ..Default::default()
        });
        // With the production deadlines: the pass blocks without giving up.
        let reconciler = spawn_placement_reconciler(
            "worker".into(),
            metrics_rx,
            directory_rx,
            0,
            None,
            commands,
            CancellationToken::new(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(root.path().to_path_buf()),
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            None,
        );
        let mut polled_at = Vec::new();
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            while let Some(command) = received.recv().await {
                match command {
                    AgentCommand::Status { response } => {
                        let _ = response.send(Vec::new());
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        if polled_at.is_empty() {
                            tokio::time::sleep(RECONCILE_INTERVAL.mul_f32(2.25)).await;
                        }
                        polled_at.push(tokio::time::Instant::now());
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                        if polled_at.len() == 3 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the reconciler stopped polling");
        reconciler.abort();
        leader.server.abort();
        let gap = polled_at[2] - polled_at[1];
        assert!(gap > RECONCILE_INTERVAL / 2, "polled again after {gap:?}");
    }

    fn reconciler_for_deadline_test(
        address: std::net::SocketAddr,
        directory: &std::path::Path,
        commands: mpsc::Sender<AgentCommand>,
    ) -> tokio::task::JoinHandle<()> {
        reconciler_with_retire_deadline(address, directory, commands, Duration::from_secs(2))
    }

    fn reconciler_with_retire_deadline(
        address: std::net::SocketAddr,
        directory: &std::path::Path,
        commands: mpsc::Sender<AgentCommand>,
        retire_timeout: Duration,
    ) -> tokio::task::JoinHandle<()> {
        reconciler_with_backoff(
            address,
            directory,
            commands,
            retire_timeout,
            crate::cluster::deploy_backoff::DeployBackoff::default(),
        )
    }

    fn reconciler_with_backoff(
        address: std::net::SocketAddr,
        directory: &std::path::Path,
        commands: mpsc::Sender<AgentCommand>,
        retire_timeout: Duration,
        backoff: crate::cluster::deploy_backoff::DeployBackoff,
    ) -> tokio::task::JoinHandle<()> {
        reconciler_with_events(address, directory, commands, retire_timeout, backoff, None)
    }

    fn reconciler_with_events(
        address: std::net::SocketAddr,
        directory: &std::path::Path,
        commands: mpsc::Sender<AgentCommand>,
        retire_timeout: Duration,
        backoff: crate::cluster::deploy_backoff::DeployBackoff,
        events: Option<Arc<tokio::sync::RwLock<crate::bun::events::EventStore>>>,
    ) -> tokio::task::JoinHandle<()> {
        let (_, metrics_rx) = watch::channel(openraft::RaftMetrics::new_initial(1));
        let (_, directory_rx) = watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: address,
                reporting_address: address,
            }),
            ..Default::default()
        });
        // Every stall these tests inject is permanent, so a shorter deadline
        // proves the same bound without waiting out the production ten
        // seconds. Two seconds still leaves a loaded runner's local round
        // trips well inside it; a spurious expiry only retries next tick.
        spawn_placement_reconciler_with_io_timeout(
            "worker".into(),
            metrics_rx,
            directory_rx,
            0,
            None,
            commands,
            CancellationToken::new(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(directory.to_path_buf()),
            Duration::from_secs(2),
            retire_timeout,
            backoff,
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            events,
        )
    }

    /// The production retirement deadline outlasts a stop that waits out the
    /// whole grace and then force-kills, plus time queued behind other work.
    #[test]
    fn retirement_deadline_outlasts_a_stubborn_stop() {
        let confirmation =
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout();
        let deadline = retire_timeout(RECONCILE_IO_TIMEOUT, confirmation);
        assert!(deadline > crate::bun::agent::stop_completion_bound(confirmation));
        assert!(deadline > RECONCILE_IO_TIMEOUT);
    }

    fn applied(spec_toml: &str) -> AssignmentState {
        let spec: AppSpec = toml::from_str(spec_toml).unwrap();
        AssignmentState::Applied {
            fingerprint: serde_json::to_string(&spec).unwrap(),
        }
    }

    /// #1309: the deadline for retiring an app grows with its own stop
    /// hooks: the whole `pre_stop` bound, and as much of `stop_grace` as
    /// the node's own grace doesn't already cover.
    #[test]
    fn the_retirement_deadline_grows_with_pre_stop_and_a_long_stop_grace() {
        let base = Duration::from_secs(50);
        let confirmation = Duration::from_secs(5);
        let state = applied(
            "image = \"app:v1\"\nstop_grace = \"2m\"\n\
             pre_stop = [\"/bin/drain\"]\npre_stop_timeout = \"45s\"\n",
        );
        assert_eq!(
            retirement_deadline(base, Some(&state), confirmation),
            base + Duration::from_secs(120 - 10) + Duration::from_secs(45)
        );
    }

    #[test]
    fn a_short_stop_grace_never_shortens_the_retirement_deadline() {
        let base = Duration::from_secs(50);
        let state = applied("image = \"app:v1\"\nstop_grace = \"2s\"\n");
        assert_eq!(
            retirement_deadline(base, Some(&state), Duration::from_secs(5)),
            base
        );
    }

    /// Each sidecar stops after its app, one at a time, with the node's
    /// grace and its own confirmations.
    #[test]
    fn each_sidecar_adds_its_own_stop_to_the_retirement_deadline() {
        let base = Duration::from_secs(50);
        let confirmation = Duration::from_secs(5);
        let state = applied(
            "image = \"app:v1\"\n\
             [[sidecar]]\nname = \"proxy\"\nimage = \"envoy:v1\"\n\
             [[sidecar]]\nname = \"logs\"\ncommand = [\"/bin/ship\"]\n",
        );
        let one_sidecar = Duration::from_secs(10) + confirmation * 4;
        // And one ask that releases the app's network after them (#1315).
        assert_eq!(
            retirement_deadline(base, Some(&state), confirmation),
            base + one_sidecar * 2 + confirmation
        );
    }

    /// Only an applied assignment records the spec it ran. A pending one
    /// (or an unreadable record) keeps the node's deadline.
    #[test]
    fn a_pending_or_unreadable_assignment_keeps_the_base_deadline() {
        let base = Duration::from_secs(50);
        let confirmation = Duration::from_secs(5);
        assert_eq!(
            retirement_deadline(base, Some(&AssignmentState::Pending), confirmation),
            base
        );
        assert_eq!(retirement_deadline(base, None, confirmation), base);
        let garbled = AssignmentState::Applied {
            fingerprint: "not a spec".into(),
        };
        assert_eq!(
            retirement_deadline(base, Some(&garbled), confirmation),
            base
        );
    }

    /// #1309: an app whose `pre_stop` outlasts the node's retirement
    /// deadline still retires on its first attempt. Before, the deadline
    /// passed mid-stop, the retirement was retried and joined the stop
    /// still running instead of finishing cleanly.
    #[tokio::test]
    async fn an_app_whose_stop_hooks_outlast_the_base_deadline_retires_first_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(|| async { axum::Json(NodeAssignments::default()) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        crate::cluster::applied::save(
            &checkpoint,
            &[(
                ("hooked".to_string(), "default".to_string()),
                applied(
                    "image = \"app:v1\"\npre_stop = [\"/bin/drain\"]\n\
                     pre_stop_timeout = \"3s\"\n",
                ),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        // The node's own deadline is one second; the app's pre_stop may
        // take three, and this stop takes two.
        let stop_takes = Duration::from_secs(2);
        let (commands, mut received) = mpsc::channel(8);
        let reconciler =
            reconciler_with_retire_deadline(address, root.path(), commands, Duration::from_secs(1));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = attempts.clone();
        // The instance runs, so the restarted reconciler keeps the applied
        // spec, and with it the app's stop hooks.
        let running = crate::bun::agent::InstanceStatus {
            id: "default__hooked-0".into(),
            app_name: "hooked".into(),
            namespace: "default".into(),
            state: "ready".into(),
            restart_count: 0,
            host_port: None,
            exit_code: None,
            pid: Some(42),
            runtime_unknown: false,
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        };
        let agent = tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                match command {
                    AgentCommand::Status { response } => {
                        let _ = response.send(vec![running.clone()]);
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                    }
                    AgentCommand::Retire { response, .. } => {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        tokio::spawn(async move {
                            tokio::time::sleep(stop_takes).await;
                            let _ = response.send(Ok(()));
                        });
                    }
                    _ => {}
                }
            }
        });

        tokio::time::timeout(Duration::from_secs(45), async {
            while !crate::cluster::applied::load(&checkpoint)
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the retirement never completed");
        reconciler.abort();
        let _ = reconciler.await;
        agent.abort();
        let _ = agent.await;
        server.abort();
        let _ = server.await;

        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the retirement must wait out the app's pre_stop, not time out and retry"
        );
    }

    /// A released lease's owner first waits for its next poll, then retires,
    /// then acknowledges: the bound covers all three, not the retirement alone.
    #[test]
    fn lease_retirement_bound_covers_poll_retirement_and_acknowledgement() {
        let confirmation =
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout();
        let bound = lease_retirement_bound(confirmation);
        assert!(bound > retire_timeout(RECONCILE_IO_TIMEOUT, confirmation) + RECONCILE_INTERVAL);
        assert!(bound > Duration::from_secs(30), "{bound:?}");
    }

    /// V02 soak: retirements of SIGTERM-ignoring apps ran one at a time, each
    /// timing out ("exceeded ten seconds") before its stop could finish. A
    /// cycle's retirements now wait side by side: all three stops are in
    /// flight at once, and each succeeds on its first attempt.
    ///
    /// The test measures the overlap itself, not the wall time. Wall time
    /// also counts the checkpoint writes after each stop, and with the
    /// host's disk busy those took 3.66 s against a 3 s bound although the
    /// stops overlapped (#2305). Serial stops still fail: the next one
    /// starts only after the last one ends.
    #[tokio::test]
    async fn a_cycles_retirements_wait_out_their_stops_side_by_side() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(|| async { axum::Json(NodeAssignments::default()) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let apps = ["first", "second", "third"];
        crate::cluster::applied::save(
            &checkpoint,
            &apps
                .iter()
                .map(|app| {
                    (
                        (app.to_string(), "default".to_string()),
                        AssignmentState::Pending,
                    )
                })
                .collect(),
        )
        .unwrap();
        let grace = Duration::from_millis(1500);
        let (commands, mut received) = mpsc::channel(8);
        // Ten graces, not two: a busy host queues the stand-in's stops, and
        // the overlap below is what tells side by side from serial (#2955).
        let reconciler =
            reconciler_with_retire_deadline(address, root.path(), commands, grace * 10);
        // A stand-in agent whose every stop waits out the grace, concurrently,
        // recording when each stop starts and ends.
        let retirements = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stopped = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ended = stopped.clone();
        let recorded = retirements.clone();
        let agent = tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                match command {
                    AgentCommand::Status { response } => {
                        let _ = response.send(vec![]);
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                    }
                    AgentCommand::Retire {
                        app_name, response, ..
                    } => {
                        recorded
                            .lock()
                            .unwrap()
                            .push((app_name, std::time::Instant::now()));
                        let ended = ended.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(grace).await;
                            ended.lock().unwrap().push(std::time::Instant::now());
                            let _ = response.send(Ok(()));
                        });
                    }
                    _ => {}
                }
            }
        });

        // Inside nextest's 60 s kill, so a stuck retirement says so itself.
        tokio::time::timeout(Duration::from_secs(45), async {
            while !crate::cluster::applied::load(&checkpoint)
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("retirements never completed");
        reconciler.abort();
        let _ = reconciler.await;
        agent.abort();
        let _ = agent.await;
        server.abort();
        let _ = server.await;

        let retirements = retirements.lock().unwrap().clone();
        let mut names: Vec<_> = retirements.iter().map(|(name, _)| name.as_str()).collect();
        names.sort();
        assert_eq!(
            names, apps,
            "each retirement must succeed on its first attempt"
        );
        // Every stop is in flight at one instant: the last to start began
        // before the first to end finished.
        let last_start = retirements.iter().map(|(_, at)| *at).max().unwrap();
        let first_end = *stopped.lock().unwrap().iter().min().unwrap();
        assert!(
            last_start < first_end,
            "retirements serialised: the last stop started {:?} after the first ended",
            last_start - first_end
        );
    }

    /// #657 review, H1: a source whose runtime still lists its replica as
    /// stopping (a slow stop, or a retirement that timed out) fences it, but
    /// never reports `Fenced` until the runtime says it has stopped.
    #[tokio::test]
    async fn a_source_whose_stop_is_slow_reports_fenced_only_once_it_has_stopped() {
        use crate::moves::node::{MoveOrder, MoveReport, NodeMoves};
        use crate::moves::{MoveId, MovePhase, Replica};
        let replica = Replica {
            app: crate::meat::types::AppId::new("web", "default"),
            ordinal: 0,
        };
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![assigned("web", "default", SCALED_WEB)],
            moves: NodeMoves {
                outgoing: vec![MoveOrder {
                    id: MoveId(1),
                    replica: replica.clone(),
                    epoch: 0,
                    phase: MovePhase::Prepared,
                    volumes: Vec::new(),
                    peer: None,
                    sized: false,
                    failover_cut: None,
                    restore: None,
                }],
                incoming: vec![],
            },
            ..Default::default()
        })
        .await;
        let root = tempfile::tempdir().unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_with_retire_deadline(
            leader.address,
            root.path(),
            commands,
            Duration::from_millis(500),
        );
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let has_stopped = stopped.clone();
        let agent = tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                if let AgentCommand::Status { response } = command {
                    let state = if has_stopped.load(std::sync::atomic::Ordering::SeqCst) {
                        "stopped"
                    } else {
                        "stopping"
                    };
                    let instance = serde_json::from_value(serde_json::json!({
                        "id": "default__web-0", "app_name": "web", "namespace": "default",
                        "state": state, "restart_count": 0, "host_port": null, "pid": null,
                    }))
                    .unwrap();
                    let _ = response.send(vec![instance]);
                } else if let Some(AgentCommand::Retire { .. }) = answer_housekeeping(command) {
                    // A stop that hangs: never answered.
                }
            }
        });
        let fenced = || {
            leader
                .move_reports
                .lock()
                .unwrap()
                .iter()
                .any(|report| matches!(report, MoveReport::Fenced { .. }))
        };
        assert!(
            !leader.within_cycles(6, fenced).await,
            "Fenced while the replica was still stopping"
        );
        let fence = crate::moves::fence::load(&crate::moves::fence::path(root.path())).unwrap();
        assert_eq!(fence.retired_at(&replica), Some(0), "fenced on disk first");
        stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            leader.within_cycles(6, fenced).await,
            "never reported Fenced once stopped"
        );
        reconciler.abort();
        let _ = reconciler.await;
        agent.abort();
        let _ = agent.await;
    }

    /// A stand-in leader whose placement answer a test rewrites as it goes,
    /// counting every lease-retirement acknowledgement it receives.
    struct ScriptedLeader {
        assignments: Arc<std::sync::Mutex<NodeAssignments>>,
        acknowledgements: Arc<std::sync::atomic::AtomicUsize>,
        /// Every placement poll a node made: one per reconcile cycle while
        /// nothing deploys, so a test can wait out cycles, not seconds.
        polls: Arc<std::sync::atomic::AtomicUsize>,
        /// Every `/v1/rollouts/failed` report a node posted.
        rollout_failures: Arc<std::sync::atomic::AtomicUsize>,
        /// Every move report a node posted (#657).
        move_reports: Arc<std::sync::Mutex<Vec<crate::moves::node::MoveReport>>>,
        /// The desired apps it answers; a 503 while `None`.
        desired_apps:
            Arc<std::sync::Mutex<Option<Vec<crate::bun::diagnostics::DesiredAppEvidence>>>>,
        address: std::net::SocketAddr,
        server: tokio::task::JoinHandle<()>,
    }

    impl ScriptedLeader {
        async fn serve(initial: NodeAssignments) -> Self {
            let assignments = Arc::new(std::sync::Mutex::new(initial));
            let acknowledgements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let served = assignments.clone();
            let counted = acknowledgements.clone();
            let rollout_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let reported = rollout_failures.clone();
            let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let polled = polls.clone();
            let move_reports = Arc::new(std::sync::Mutex::new(Vec::new()));
            let moved = move_reports.clone();
            let desired_apps = Arc::new(std::sync::Mutex::new(None));
            let desired = desired_apps.clone();
            let router = axum::Router::new()
                .route(
                    "/v1/diagnostics/apps",
                    axum::routing::get(move || {
                        let rows: Option<Vec<_>> = desired.lock().unwrap().clone();
                        async move {
                            rows.map(axum::Json)
                                .ok_or(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                        }
                    }),
                )
                .route(
                    "/v1/moves/report",
                    axum::routing::post(
                        move |axum::Json(posted): axum::Json<crate::moves::node::NodeReports>| {
                            moved.lock().unwrap().extend(posted.reports);
                            async { axum::http::StatusCode::OK }
                        },
                    ),
                )
                .route(
                    "/v1/rollouts/failed",
                    axum::routing::post(move || {
                        reported.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async { axum::http::StatusCode::NO_CONTENT }
                    }),
                )
                .route(
                    "/v1/placements/worker",
                    axum::routing::get(move || {
                        polled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let current = served.lock().unwrap().clone();
                        async move { axum::Json(current) }
                    }),
                )
                .route(
                    "/v1/test/leases/retired",
                    axum::routing::post(move || {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async { axum::http::StatusCode::NO_CONTENT }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Self {
                assignments,
                acknowledgements,
                polls,
                rollout_failures,
                move_reports,
                desired_apps,
                address,
                server,
            }
        }

        fn assign(&self, assignments: NodeAssignments) {
            *self.assignments.lock().unwrap() = assignments;
        }

        fn acknowledged(&self) -> usize {
            self.acknowledgements
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn polled(&self) -> usize {
            self.polls.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Wait until `done` holds or the node has polled `cycles` more
        /// times, whichever is first, and say whether `done` held. A busy
        /// host stretches the cycles, not the verdict (#2955); the hang
        /// guard is for a reconciler that stopped polling.
        async fn within_cycles(&self, cycles: usize, mut done: impl FnMut() -> bool) -> bool {
            let until = self.polled() + cycles;
            tokio::time::timeout(RECONCILE_HANG_GUARD, async {
                loop {
                    if done() {
                        return true;
                    }
                    if self.polled() >= until {
                        return done();
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the reconciler stopped polling")
        }
    }

    /// How long a reconciler test waits for something a cycle or two should
    /// do. It's a hang guard, inside nextest's 60 s kill: a busy host makes
    /// a 2 s cycle take many seconds, and a fixed few cycles' worth of wall
    /// time failed healthy runs (#2955).
    const RECONCILE_HANG_GUARD: Duration = Duration::from_secs(45);

    /// Answer the reconciler's inventory and discovery requests as a healthy
    /// agent does, and hand every other command back to the test.
    fn answer_housekeeping(command: AgentCommand) -> Option<AgentCommand> {
        match command {
            AgentCommand::Status { response } => {
                let _ = response.send(vec![]);
                None
            }
            AgentCommand::SyncClusterConsumer { response, .. } => {
                let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                    published: true,
                    receipts: vec![],
                    requires_allocations: false,
                }));
                None
            }
            AgentCommand::RecordConvergedRollouts { .. } => None,
            other => Some(other),
        }
    }

    fn assigned(name: &str, namespace: &str, toml: &str) -> NodeAssignment {
        NodeAssignment {
            held: false,
            existing_volumes_only: false,
            name: name.into(),
            namespace: namespace.into(),
            ordinals: vec![0],
            spec: spec_from_toml(toml),
        }
    }

    /// #631: a node's share of an app leaves its resilience goals out, so
    /// declaring a goal changes no node's fingerprint and redeploys nothing.
    #[test]
    fn a_nodes_share_leaves_the_resilience_goals_out() {
        let plain = assigned("web", "default", "[app.web]\nimage = \"app:v1\"");
        let goal = assigned(
            "web",
            "default",
            "[app.web]\nimage = \"app:v1\"\n[app.web.placement]\nsurvive_node_loss = true\nspread_across = \"zone\"",
        );
        assert_eq!(
            serde_json::to_string(&node_share_spec(&plain)).unwrap(),
            serde_json::to_string(&node_share_spec(&goal)).unwrap()
        );
    }

    /// #2114: a node renews writer leases for exactly the protected
    /// replicas the leader places on it, at their epochs.
    #[test]
    fn writer_leases_cover_the_protected_replicas_placed_here() {
        let mut db = assigned("db", "default", "[app.db]\nimage = 'postgres:17'");
        db.ordinals = vec![0, 2];
        let web = assigned("web", "default", "[app.web]\nimage = 'nginx'");
        let assignments = NodeAssignments {
            apps: vec![db, web],
            epochs: vec![crate::moves::node::ReplicaGrant {
                replica: crate::moves::Replica {
                    app: crate::meat::types::AppId::new("db", "default"),
                    ordinal: 2,
                },
                epoch: 5,
            }],
            ..Default::default()
        };
        let only_db = |spec: &AppSpec| spec.image.as_deref() == Some("postgres:17");
        let placed = writer_lease_placements(&assignments, only_db);
        let replica = |ordinal| crate::moves::Replica {
            app: crate::meat::types::AppId::new("db", "default"),
            ordinal,
        };
        assert_eq!(
            placed,
            std::collections::BTreeMap::from([(replica(0), 0), (replica(2), 5)])
        );
        assert!(writer_lease_placements(&assignments, |_| false).is_empty());
    }

    /// #3367: the snapshot sweep takes what the leader places here, and
    /// knows which of it has a standby, so it takes those only under the
    /// writer lease.
    #[test]
    fn the_snapshot_sweep_sees_every_app_placed_here_and_which_has_a_standby() {
        use crate::bun::snapshot_scope::Protection;
        let db = assigned("db", "default", "[app.db]\nimage = 'postgres:17'");
        let web = assigned("web", "shop", "[app.web]\nimage = 'nginx'");
        let assignments = NodeAssignments {
            apps: vec![db, web],
            ..Default::default()
        };
        let only_db = |spec: &AppSpec| spec.image.as_deref() == Some("postgres:17");
        let placed = snapshot_placements(&assignments, only_db);
        let app = crate::meat::types::AppId::new;
        assert_eq!(
            placed.protection(&app("db", "default")),
            Some(Protection::Standby)
        );
        assert_eq!(
            placed.protection(&app("web", "shop")),
            Some(Protection::Plain)
        );
        assert_eq!(placed.protection(&app("web", "default")), None);
    }

    /// The snapshot scope's record for the test reconciler's node, once
    /// `wanted` holds of it.
    async fn snapshot_placement(
        wanted: impl Fn(&crate::bun::snapshot_scope::PlacedApps) -> bool,
    ) -> crate::bun::snapshot_scope::PlacedApps {
        loop {
            if let Some(placed) = crate::bun::snapshot_scope::placed_on("worker")
                && wanted(&placed)
            {
                return placed;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    const PROTECTED_DB: &str = "[app.db]\nimage = 'postgres:17'\n[[app.db.volumes]]\n\
         path = '/data'\n[app.db.standby]\nmax_loss = '5m'";

    /// #3367 review: the snapshot sweep reads what the reconciler records,
    /// so a reconciler that stopped recording it would end every scheduled
    /// snapshot in the cluster. One placement poll is enough to know what's
    /// here, and which of it has a standby.
    #[tokio::test]
    async fn a_placement_poll_tells_the_snapshot_sweep_what_is_placed_here() {
        use crate::bun::snapshot_scope::{PlacedApps, Protection};
        use crate::meat::types::AppId;
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![
                assigned("db", "default", PROTECTED_DB),
                assigned("web", "shop", "[app.web]\nimage = 'nginx'"),
            ],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let mut wanted = PlacedApps::default();
        wanted.insert(AppId::new("db", "default"), Protection::Standby);
        wanted.insert(AppId::new("web", "shop"), Protection::Plain);
        let recorded = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            tokio::select! {
                placed = snapshot_placement(|placed| *placed == wanted) => placed,
                () = async {
                    let mut unanswered = Vec::new();
                    while let Some(command) = received.recv().await {
                        unanswered.extend(answer_housekeeping(command));
                    }
                    std::future::pending().await
                } => unreachable!("the pending future never ends"),
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        assert_eq!(recorded.expect("the poll was never recorded"), wanted);
    }

    /// What a node did about `db`, which its checkpoint says it owns and the
    /// leader no longer places on it.
    struct Departure {
        /// The last snapshots it tried.
        last_snapshots: usize,
        /// Whether it tried one before the replica's stop was confirmed.
        before_the_stop: bool,
        /// Whether it still owned `db` while the leader couldn't say why.
        owned_meanwhile: bool,
        /// Whether it owned `db` at the end.
        owned: bool,
    }

    /// Run a node that has just started and owns `db`, from a checkpoint a
    /// Bun before it wrote, until the leader has answered `desired` for
    /// several cycles. At first the leader answers 503.
    async fn departure(desired: Vec<crate::bun::diagnostics::DesiredAppEvidence>) -> Departure {
        departure_after(None, desired).await
    }

    /// [`departure`], with what the leader answers at first.
    async fn departure_after(
        first: Option<Vec<crate::bun::diagnostics::DesiredAppEvidence>>,
        desired: Vec<crate::bun::diagnostics::DesiredAppEvidence>,
    ) -> Departure {
        use std::sync::atomic::Ordering::SeqCst;
        let leader = ScriptedLeader::serve(NodeAssignments::default()).await;
        *leader.desired_apps.lock().unwrap() = first;
        let root = crate::process_scratch::ScratchDir::new();
        let volumes = crate::process_scratch::ScratchDir::new();
        crate::grill::volume::VolumeManager::new(volumes.path())
            .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
            .unwrap();
        let mut taken = crate::bun::last_snapshot::FinalSnapshots::register_with(
            "worker",
            volumes.path().to_path_buf(),
            Arc::new(|dir, app, volume, now| {
                crate::grill::snapshot::SnapshotManager::new(dir)
                    .create(&app.namespace, &app.name, volume, None, now)
                    .map(|_| ())
            }),
            Duration::from_millis(50),
        );
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let key = ("db".to_string(), "default".to_string());
        crate::cluster::applied::save(
            &checkpoint,
            &[(key.clone(), AssignmentState::Pending)]
                .into_iter()
                .collect(),
        )
        .unwrap();
        let owned = || {
            crate::cluster::applied::load(&checkpoint)
                .unwrap()
                .contains_key(&key)
        };
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let mut departure = Departure {
            last_snapshots: 0,
            before_the_stop: false,
            owned_meanwhile: false,
            owned: true,
        };
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            let mut answered_at = None;
            let mut stopped_at = None;
            loop {
                let polls = leader.polls.load(SeqCst);
                if answered_at.is_some_and(|at| polls > at + 4) {
                    return;
                }
                if answered_at.is_none() && stopped_at.is_some_and(|at| polls > at + 2) {
                    departure.owned_meanwhile = owned();
                    *leader.desired_apps.lock().unwrap() = Some(desired.clone());
                    answered_at = Some(polls);
                }
                tokio::select! {
                    command = received.recv() => match answer_housekeeping(command.unwrap()) {
                        Some(AgentCommand::Retire { response, .. }) => {
                            stopped_at.get_or_insert(polls);
                            let _ = response.send(Ok(()));
                        }
                        Some(other) => drop(other),
                        None => {}
                    },
                    Some(report) = taken.recv() => {
                        // A plain directory can't be snapshotted, so the try
                        // shows as an error.
                        departure.last_snapshots += report.created + report.errors.len();
                        departure.before_the_stop |= stopped_at.is_none();
                    }
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        })
        .await
        .expect("the reconciler stopped polling");
        reconciler.abort();
        let _ = reconciler.await;
        departure.owned = owned();
        departure
    }

    /// #3367: an app stopped at home leaves exactly one last snapshot, taken
    /// after its replica has stopped. Bun restarted in between here, and the
    /// leader was out of reach at first: the checkpoint keeps the app until
    /// the snapshot has been taken, so neither loses it.
    #[tokio::test]
    async fn a_stopped_app_leaves_one_last_snapshot_after_its_replica_has_stopped() {
        let stopped = crate::bun::snapshot_worker::tests::stopped_app("db", "worker");
        let departure = departure(vec![stopped]).await;
        assert!(departure.owned_meanwhile, "db was forgotten unsnapshotted");
        assert_eq!(departure.last_snapshots, 1);
        assert!(!departure.before_the_stop);
        assert!(!departure.owned, "db is settled once its snapshot is taken");
    }

    /// #3367: a home that was cut off comes back to find the app failed over
    /// and then stopped on its new home. Its own copy is stale, so it
    /// archives nothing.
    #[tokio::test]
    async fn an_app_stopped_on_another_home_leaves_no_last_snapshot_here() {
        let stopped = crate::bun::snapshot_worker::tests::stopped_app("db", "elsewhere");
        let departure = departure(vec![stopped]).await;
        assert_eq!(departure.last_snapshots, 0);
        assert!(!departure.owned);
    }

    /// #3367: nobody can say any more where a deleted app lived last, so it
    /// leaves no last snapshot; and it doesn't stay owned for want of one.
    #[tokio::test]
    async fn a_deleted_app_leaves_no_last_snapshot() {
        let departure = departure(Vec::new()).await;
        assert_eq!(departure.last_snapshots, 0);
        assert!(!departure.owned);
    }

    /// The council's state once `db`, a volume app with a replica on each of
    /// `nodes`, has had `worker` drained by force and the pass after it has
    /// been committed.
    fn worker_drained_by_force(nodes: &[&str]) -> DesiredState {
        let db = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        let mut spec = app_with_volume(100);
        spec.replicas = Replicas::Fixed(nodes.len() as u32);
        desired.apps.insert(db.clone(), spec);
        desired.scheduling.insert(db.clone(), placed_on(nodes));
        desired.last_placed_nodes.insert(
            db.clone(),
            (0..)
                .zip(nodes.iter().map(|node| NodeId::new(*node)))
                .collect(),
        );
        drain_node(&mut desired, "worker", true);
        commit_pass(&mut desired);
        let left: Vec<&str> = desired.scheduling[&db]
            .iter()
            .map(|placement| placement.node_id.0.as_str())
            .collect();
        let others: Vec<&str> = nodes.iter().copied().filter(|n| *n != "worker").collect();
        assert_eq!(left, others, "the pass drops only the forced replica");
        desired
    }

    /// Run the scheduler's pass over `desired` on two nodes and commit it as
    /// the council does.
    fn commit_pass(desired: &mut DesiredState) {
        let mut cache = ClusterStateCache::new();
        for node in ["worker", "n2"] {
            cache.set_node(sched_node(node, 4000, BTreeMap::new()));
        }
        for decision in plan_with_cordons(&mut cache, desired, &["worker", "n2"]) {
            desired
                .scheduling
                .insert(decision.app_id.clone(), decision.placements);
            record_homes(desired, &decision.app_id);
        }
    }

    fn leaders_rows(desired: &DesiredState) -> Vec<crate::bun::diagnostics::DesiredAppEvidence> {
        crate::bun::api::council_app_evidence(desired, None, &Default::default())
    }

    /// #3367 review: a forced drain stops a volume app where it is, as
    /// `relish stop` does, so what it wrote since the last sweep needs a
    /// last snapshot just as much. Bun restarted between the stop and the
    /// snapshot here (see [`departure`]), and still takes exactly one.
    #[tokio::test]
    async fn a_forced_drain_of_a_one_replica_app_leaves_one_last_snapshot() {
        let departure = departure(leaders_rows(&worker_drained_by_force(&["worker"]))).await;
        assert_eq!(departure.last_snapshots, 1);
        assert!(!departure.before_the_stop);
        assert!(!departure.owned);
    }

    /// #3367 review: with a replica left on another node, the app isn't
    /// stopped, so the leader has to say that this one holds a replica the
    /// drain stopped.
    #[tokio::test]
    async fn a_forced_drain_of_one_of_two_replicas_leaves_one_last_snapshot() {
        let desired = worker_drained_by_force(&["worker", "n2"]);
        let departure = departure(leaders_rows(&desired)).await;
        assert_eq!(departure.last_snapshots, 1);
        assert!(!departure.before_the_stop);
        assert!(!departure.owned);
    }

    /// #3367 review: a cold move stops its source's replica, and then the
    /// drain is forced, which cancels the move and leaves the data here. The
    /// node waits for the move to end one way or the other before it decides.
    #[tokio::test]
    async fn a_replica_stopped_for_a_move_the_drain_then_cancelled_leaves_one_last_snapshot() {
        let mut moving = leaders_rows(&worker_drained_by_force(&["worker"]));
        let forced = moving.clone();
        let mut moving_row = serde_json::to_value(&moving[0]).unwrap();
        moving_row
            .as_object_mut()
            .unwrap()
            .remove("force_stopped_on");
        moving_row["moving_copies"] = serde_json::json!(["n2", "worker"]);
        moving[0] = serde_json::from_value(moving_row).unwrap();
        let departure = departure_after(Some(moving), forced).await;
        assert!(departure.owned_meanwhile, "db was forgotten mid-move");
        assert_eq!(departure.last_snapshots, 1);
        assert!(!departure.owned);
    }

    /// #3367 review: a completed `--move-volumes` move takes the app's data
    /// with it, and the copy left here is an old one.
    #[tokio::test]
    async fn an_app_a_drain_moved_with_its_volumes_leaves_no_last_snapshot() {
        let mut desired = worker_drained_by_force(&["worker"]);
        drain_node(&mut desired, "worker", false);
        let db = AppId::new("db", "default");
        desired.scheduling.insert(db.clone(), placed_on(&["n2"]));
        desired
            .last_placed_nodes
            .insert(db, [(0, NodeId::new("n2"))].into());
        let departure = departure(leaders_rows(&desired)).await;
        assert_eq!(departure.last_snapshots, 0);
        assert!(!departure.owned);
    }

    /// #3367 review: an app with no managed volume moves off by an ordinary
    /// drain. A volume of its name still here is from an older spec.
    #[tokio::test]
    async fn an_app_an_ordinary_drain_moved_leaves_no_last_snapshot() {
        let db = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(db.clone(), app_spec(100, 1));
        desired.scheduling.insert(db.clone(), placed_on(&["n2"]));
        desired
            .last_placed_nodes
            .insert(db, [(0, NodeId::new("n2"))].into());
        drain_node(&mut desired, "worker", false);
        let departure = departure(leaders_rows(&desired)).await;
        assert_eq!(departure.last_snapshots, 0);
        assert!(!departure.owned);
    }

    /// #3367 review: the node is uncordoned before it has asked. The app is
    /// coming back here, where the schedule takes it again, so there's no
    /// last snapshot, and it's free to start.
    #[tokio::test]
    async fn an_uncordon_before_the_last_snapshot_leaves_none() {
        let mut desired = worker_drained_by_force(&["worker"]);
        desired.drains.clear();
        desired
            .cordons
            .clear("worker", crate::cluster::cordon::CordonReason::Drain);
        let departure = departure(leaders_rows(&desired)).await;
        assert_eq!(departure.last_snapshots, 0);
        assert!(!departure.owned);
        commit_pass(&mut desired);
        assert_eq!(
            desired.scheduling[&AppId::new("db", "default")],
            placed_on(&["worker"])
        );
    }

    /// Follow-up to #3367 and #3227: a scale-down takes the replica the
    /// forced drain holds stopped before a running one, and then that
    /// replica is gone for good. Like any replica a scale-down retires, it
    /// leaves no last snapshot.
    #[tokio::test]
    async fn a_force_stopped_replica_a_scale_down_retires_leaves_no_last_snapshot() {
        let mut desired = worker_drained_by_force(&["worker", "n2"]);
        let db = AppId::new("db", "default");
        assert_eq!(leaders_rows(&desired)[0].force_stopped_on, ["worker"]);
        desired.apps.get_mut(&db).unwrap().replicas = Replicas::Fixed(1);
        // The council does this in the entry that changes the count.
        record_homes(&mut desired, &db);
        crate::cluster::drain::settle_forced_stops(&mut desired);
        commit_pass(&mut desired);
        let placed = &desired.scheduling[&db];
        assert_eq!((placed.len(), placed[0].node_id.0.as_str()), (1, "n2"));
        let departure = departure(leaders_rows(&desired)).await;
        assert_eq!(departure.last_snapshots, 0);
        assert!(!departure.owned);
    }

    /// Follow-up to #3367: on a disk that hangs, every snapshot outlasts the
    /// reconciler's patience. The wait is for the pass, not for each app, so
    /// five stopped apps hold the node up no longer than one, and each has
    /// its snapshot started. The next pass waits for none of them.
    #[tokio::test]
    async fn a_hanging_disk_holds_a_pass_up_once_not_once_for_each_app() {
        const BUDGET: Duration = Duration::from_secs(2);
        const APPS: usize = 5;
        let names: Vec<String> = (0..APPS).map(|n| format!("db{n}")).collect();
        let leader = ScriptedLeader::serve(NodeAssignments::default()).await;
        let row = crate::bun::snapshot_worker::tests::stopped_app;
        let rows = names.iter().map(|name| row(name, "hung-disk")).collect();
        *leader.desired_apps.lock().unwrap() = Some(rows);
        let volumes = crate::process_scratch::ScratchDir::new();
        for name in &names {
            crate::grill::volume::VolumeManager::new(volumes.path())
                .create_managed_volume("default", name, std::path::Path::new("/data"), None)
                .unwrap();
        }
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = started.clone();
        // Dropped at the end, which lets every snapshot finish.
        let (disk, hung) = std::sync::mpsc::channel::<()>();
        let hung = std::sync::Mutex::new(hung);
        let _reports = crate::bun::last_snapshot::FinalSnapshots::register_with(
            "hung-disk",
            volumes.path().to_path_buf(),
            Arc::new(move |_, _, _, _| {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = hung.lock().unwrap().recv();
                Ok(())
            }),
            Duration::ZERO,
        );
        let (commands, mut received) = mpsc::channel::<AgentCommand>(8);
        let agent = tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                if let AgentCommand::Retire { response, .. } = command {
                    let _ = response.send(Ok(()));
                }
            }
        });
        let http = crate::cluster::ClusterHttp::plaintext();
        let shutdown = CancellationToken::new();
        let retirer = Retirer {
            node_name: "hung-disk",
            cmd_tx: &commands,
            cluster_http: &http,
            service_token: &None,
            checkpoint_path: None,
            shutdown: &shutdown,
            io_timeout: Duration::from_secs(10),
            retire_timeout: Duration::from_secs(10),
            stop_confirmation_timeout: Duration::from_secs(1),
            final_snapshot_budget: BUDGET,
            events: None,
        };
        let mut applied: AppliedMap = names
            .iter()
            .map(|name| ((name.clone(), "default".into()), AssignmentState::Pending))
            .collect();
        let mut waiting = crate::bun::last_snapshot::LastSnapshots::default();
        let url = format!("http://{}", leader.address);
        let mut passes = Vec::new();
        for _ in 0..2 {
            let began = std::time::Instant::now();
            retirer
                .retire_departed(
                    &mut applied,
                    &mut waiting,
                    &url,
                    &NodeAssignments::default(),
                    None,
                )
                .await
                .unwrap();
            passes.push(began.elapsed());
        }
        drop(disk);
        agent.abort();
        assert!(passes[0] >= BUDGET, "{passes:?}");
        assert!(passes[0] < 2 * BUDGET, "one wait for them all: {passes:?}");
        assert!(passes[1] < BUDGET, "they've had their wait: {passes:?}");
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), APPS);
        assert_eq!(applied.len(), APPS, "none is settled, so none is forgotten");
    }

    /// What changes for `db` once its last snapshot has failed for the first
    /// time.
    #[derive(Clone, Copy, PartialEq)]
    enum ThenDb {
        StaysStopped,
        StartsHereAgain,
        IsRestoredElsewhere,
    }

    /// How a node got on with a last snapshot that fails.
    struct FailedSnapshots {
        /// How many times it tried.
        tries: usize,
        /// Whether it still owned `db` after the first failure.
        owned_meanwhile: bool,
        /// Whether it owned `db` at the end.
        owned: bool,
        /// The warnings it recorded.
        warnings: Vec<crate::bun::events::ClusterEvent>,
    }

    /// Run a node that owns `db`, which `relish stop` has stopped, and whose
    /// disk is full for the first `failures` last snapshots, until `db` is
    /// settled and some cycles more.
    async fn failed_last_snapshots(failures: usize, then: ThenDb) -> FailedSnapshots {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let row = crate::bun::snapshot_worker::tests::stopped_app;
        let leader = ScriptedLeader::serve(NodeAssignments::default()).await;
        *leader.desired_apps.lock().unwrap() = Some(vec![row("db", "worker")]);
        let root = crate::process_scratch::ScratchDir::new();
        let volumes = crate::process_scratch::ScratchDir::new();
        crate::grill::volume::VolumeManager::new(volumes.path())
            .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
            .unwrap();
        let tries = Arc::new(AtomicUsize::new(0));
        let counted = tries.clone();
        let _reports = crate::bun::last_snapshot::FinalSnapshots::register_with(
            "worker",
            volumes.path().to_path_buf(),
            Arc::new(move |_, _, _, _| {
                if counted.fetch_add(1, SeqCst) < failures {
                    return Err(crate::grill::snapshot::SnapshotError::Btrfs(
                        "No space left on device".into(),
                    ));
                }
                Ok(())
            }),
            Duration::from_millis(50),
        );
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let key = ("db".to_string(), "default".to_string());
        let owns = AppliedMap::from([(key.clone(), AssignmentState::Pending)]);
        crate::cluster::applied::save(&checkpoint, &owns).unwrap();
        let owned = || {
            crate::cluster::applied::load(&checkpoint)
                .unwrap()
                .contains_key(&key)
        };
        let events = Arc::new(tokio::sync::RwLock::new(
            crate::bun::events::EventStore::new(),
        ));
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_with_events(
            leader.address,
            root.path(),
            commands,
            Duration::from_secs(2),
            crate::cluster::deploy_backoff::DeployBackoff::default(),
            Some(events.clone()),
        );
        let mut owned_meanwhile = false;
        let mut deploying = None;
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            let mut changed = false;
            let mut settled_at = None;
            loop {
                let polls = leader.polls.load(SeqCst);
                if tries.load(SeqCst) > 0 && !changed {
                    changed = true;
                    match then {
                        ThenDb::StaysStopped => {}
                        ThenDb::StartsHereAgain => leader.assign(NodeAssignments {
                            apps: vec![assigned("db", "default", "[app.db]\nimage = 'db:v1'")],
                            ..Default::default()
                        }),
                        ThenDb::IsRestoredElsewhere => {
                            *leader.desired_apps.lock().unwrap() = Some(vec![row("db", "n2")]);
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    owned_meanwhile = owned();
                }
                if settled_at.is_none() && changed && (!owned() || deploying.is_some()) {
                    settled_at = Some(polls);
                }
                if settled_at.is_some_and(|at| polls > at + 3 || deploying.is_some()) {
                    return;
                }
                tokio::select! {
                    command = received.recv() => match answer_housekeeping(command.unwrap()) {
                        Some(AgentCommand::Retire { response, .. }) => {
                            let _ = response.send(Ok(()));
                        }
                        Some(AgentCommand::AdoptedPlacementMatches { response, .. }) => {
                            let _ = response.send(false);
                        }
                        // Held open: the deploy doesn't end during the test.
                        Some(AgentCommand::Deploy { events, .. }) => deploying = Some(events),
                        _ => {}
                    },
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        })
        .await
        .expect("db was never settled");
        if deploying.is_some() {
            // Long past the next try's time.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        reconciler.abort();
        let _ = reconciler.await;
        FailedSnapshots {
            tries: tries.load(SeqCst),
            owned_meanwhile,
            owned: owned(),
            warnings: events.read().await.recent(
                100,
                None,
                Some(crate::bun::events::EventSeverity::Warning),
            ),
        }
    }

    /// #3367 review: a last snapshot that fails is tried again, since no
    /// later sweep takes a stopped app. One that works ends it.
    #[tokio::test]
    async fn a_last_snapshot_that_failed_is_tried_again_until_it_works() {
        let run = failed_last_snapshots(2, ThenDb::StaysStopped).await;
        assert_eq!(run.tries, 3);
        assert!(run.owned_meanwhile, "db was forgotten unsnapshotted");
        assert!(!run.owned);
        assert!(run.warnings.is_empty(), "{:?}", run.warnings);
    }

    /// #3367 review: a disk that stays full doesn't keep the node trying for
    /// ever, and the operator hears of it.
    #[tokio::test]
    async fn a_last_snapshot_that_keeps_failing_is_given_up_with_an_event() {
        let run = failed_last_snapshots(usize::MAX, ThenDb::StaysStopped).await;
        assert_eq!(
            run.tries,
            crate::bun::last_snapshot::LAST_SNAPSHOT_TRIES as usize
        );
        assert!(!run.owned);
        let [warning] = run.warnings.as_slice() else {
            panic!("{:?}", run.warnings);
        };
        assert_eq!(warning.app.as_deref(), Some("db"));
        assert_eq!(warning.namespace.as_deref(), Some("default"));
        assert_eq!(warning.node.as_deref(), Some("worker"));
        assert_eq!(warning.details["last_snapshot"], "failed");
        assert!(warning.message.contains("No space left"), "{warning:?}");
    }

    /// #3367 review: once the app runs again its schedule takes it, and a
    /// try would snapshot a running app as its last word.
    #[tokio::test]
    async fn a_failed_last_snapshot_is_not_tried_again_once_the_app_has_started() {
        let run = failed_last_snapshots(usize::MAX, ThenDb::StartsHereAgain).await;
        assert_eq!(run.tries, 1);
        assert!(run.owned, "db is this node's to run");
        assert!(run.warnings.is_empty(), "{:?}", run.warnings);
    }

    /// #3367 review: once the app's home has changed, the copy here is an
    /// old one.
    #[tokio::test]
    async fn a_failed_last_snapshot_is_not_tried_again_once_the_home_has_changed() {
        let run = failed_last_snapshots(usize::MAX, ThenDb::IsRestoredElsewhere).await;
        assert_eq!(run.tries, 1);
        assert!(!run.owned);
        assert!(run.warnings.is_empty(), "{:?}", run.warnings);
    }

    /// #3367 review: while `api`'s deploy runs, the leader moves `db` on and
    /// a move brings `cache` here. The sweep must stop taking `db` at once,
    /// not when the deploy ends, and mustn't take `cache` yet: its copy
    /// isn't switched in until the next cycle.
    #[tokio::test]
    async fn an_app_moved_on_during_a_long_deploy_is_no_longer_snapshotted_here() {
        use crate::meat::types::AppId;
        let api = || assigned("api", "default", "[app.api]\nimage = 'api:v1'");
        let db = AppId::new("db", "default");
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![
                api(),
                assigned("db", "default", "[app.db]\nimage = 'db:v1'"),
            ],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let outcome = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            // Held open: api's deploy never ends during the test.
            let mut deploying = None;
            loop {
                tokio::select! {
                    command = received.recv() => match answer_housekeeping(command.unwrap()) {
                        Some(AgentCommand::AdoptedPlacementMatches { response, .. }) => {
                            let _ = response.send(false);
                        }
                        Some(AgentCommand::Deploy { config, events }) => {
                            assert_eq!(deployed_app(&config), "api");
                            let placed = crate::bun::snapshot_scope::placed_on("worker").unwrap();
                            assert!(placed.protection(&db).is_some(), "{placed:?}");
                            deploying = Some(events);
                            leader.assign(NodeAssignments {
                                apps: vec![
                                    api(),
                                    assigned("cache", "default", "[app.cache]\nimage = 'c:v1'"),
                                ],
                                ..Default::default()
                            });
                        }
                        _ => {}
                    },
                    placed = snapshot_placement(|placed| placed.protection(&db).is_none()),
                        if deploying.is_some() => return placed,
                }
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        let placed = outcome.expect("db was still snapshotted here during api's deploy");
        assert!(placed.protection(&AppId::new("api", "default")).is_some());
        assert!(placed.protection(&AppId::new("cache", "default")).is_none());
    }

    /// #2114: a protected app deploys only once every replica placed here
    /// holds a writer lease; an unprotected one never waits.
    #[test]
    fn a_protected_app_waits_for_its_writer_lease() {
        let db = assigned("db", "default", "[app.db]\nimage = 'postgres:17'");
        let book = crate::moves::writer_lease::LeaseBook::default();
        assert_eq!(awaits_writer_lease(&book, &db, |_| false, 0), None);
        let waiting = awaits_writer_lease(&book, &db, |_| true, 0).unwrap();
        assert!(waiting.contains("standby-protected"), "{waiting}");
        let replica = crate::moves::Replica {
            app: crate::meat::types::AppId::new("db", "default"),
            ordinal: 0,
        };
        book.place(&std::collections::BTreeMap::from([(replica.clone(), 0)]), 0);
        assert!(awaits_writer_lease(&book, &db, |_| true, 0).is_some());
        book.grant(&replica, 0, 0);
        assert_eq!(awaits_writer_lease(&book, &db, |_| true, 0), None);
    }

    fn deployed_app(config: &Config) -> String {
        config.app.keys().next().cloned().unwrap_or_default()
    }

    const SLOW_APP: &str = "[app.slow]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]";

    const SCALED_WEB: &str = "[app.web]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]";

    /// How the node's roll of the grown share ends after its refusal, as
    /// `abort_rollout` reports it.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum RefusedRoll {
        /// The first replacement was refused and the old instances are all
        /// there is: rolled back, or a halt that started nothing.
        NothingStarted { rolled_back: bool },
        /// One replacement came up healthy before the next was refused, and
        /// the halt (`auto_rollback = false`) keeps it beside the old one.
        OneHealthyKept,
    }

    impl RefusedRoll {
        fn events(self) -> Vec<ApplyEvent> {
            let mut events = Vec::new();
            if self == Self::OneHealthyKept {
                events.push(ApplyEvent::Progress {
                    message: "default__web-g1-0 healthy ✓".into(),
                });
            }
            events.push(ApplyEvent::Error {
                status: Some(crate::bun::CAPACITY_YIELDING_STATUS),
                message: "node capacity cannot admit cpu=1000m mem=16Mi; \
                          available cpu=500m mem=1314Mi"
                    .into(),
            });
            let (rolled_back, reason) = match self {
                Self::NothingStarted { rolled_back: true } => {
                    (true, "rolled back — old instances preserved")
                }
                Self::NothingStarted { rolled_back: false } => (
                    false,
                    "deploy halted: 0 healthy new instance(s) left running; \
                     0 old instance(s) already retired",
                ),
                Self::OneHealthyKept => (
                    false,
                    "deploy halted: 1 healthy new instance(s) left running; \
                     0 old instance(s) already retired",
                ),
            };
            events.push(ApplyEvent::RolloutAborted {
                app: "web".into(),
                rolled_back,
                reason: reason.into(),
            });
            events.push(ApplyEvent::Error {
                status: None,
                message: reason.into(),
            });
            events
        }
    }

    /// What the reconciler saw of a scale-up its node refused for room.
    struct RefusedScaleUp {
        /// The checkpoint's entry for `web` once the first deploy settled.
        settled: Option<AssignmentState>,
        /// Whether the same deploy was tried again within the capacity
        /// retry, well before the ordinary backoff would allow.
        retried_at_capacity_pace: bool,
        /// Whether, once the leader gave the share back to ordinal 0 alone,
        /// the node deployed it.
        redeployed_the_old_share: bool,
        rollout_failures: usize,
    }

    /// `web`'s share of ordinal 0 alone, the share this node converged on.
    fn converged_web_share() -> (AppSpec, AssignmentState) {
        let mut share = spec_from_toml(SCALED_WEB);
        share.replicas = Replicas::Fixed(1);
        share.ordinals = Some(vec![0]);
        let converged = AssignmentState::Applied {
            fingerprint: serde_json::to_string(&share).unwrap(),
        };
        (share, converged)
    }

    /// #3116: while a node rolls an app to a new version, its reports must
    /// not still name the old version as converged. The leader's guard for
    /// a carried step (#3081) waits for reports sent after it saw the step;
    /// a node that kept reporting "converged on v1, healthy" mid-way through
    /// rolling v2 would end that step on them. So the reconciler publishes
    /// the app's pending state before it asks the agent to deploy.
    #[tokio::test]
    async fn a_node_rolling_a_new_version_stops_reporting_the_old_one_as_converged() {
        let new_version =
            spec_from_toml("[app.web]\nimage = \"app:v2\"\ncommand = [\"sleep\", \"60\"]");
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![NodeAssignment {
                held: false,
                existing_volumes_only: false,
                name: "web".into(),
                namespace: "default".into(),
                ordinals: vec![0],
                spec: new_version,
            }],
            ..Default::default()
        })
        .await;
        let (_, converged) = converged_web_share();
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let key = ("web".to_string(), "default".to_string());
        crate::cluster::applied::save(&checkpoint, &[(key, converged)].into_iter().collect())
            .unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let names_web = |rollouts: &[crate::reporting::types::RolloutReport]| {
            rollouts.iter().any(|rollout| rollout.app_name == "web")
        };
        let mut last_published: Option<bool> = None;
        let outcome = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                match received.recv().await.unwrap() {
                    AgentCommand::Status { response } => {
                        let _ = response.send(vec![]);
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                    }
                    AgentCommand::AdoptedPlacementMatches { response, .. } => {
                        let _ = response.send(false);
                    }
                    AgentCommand::RecordConvergedRollouts { rollouts } => {
                        last_published = Some(names_web(&rollouts));
                    }
                    // What the node reports while this deploy runs is what
                    // it published last.
                    AgentCommand::Deploy { .. } => return last_published,
                    _ => {}
                }
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        let published = outcome.expect("the reconciler never deployed web v2");
        assert_eq!(
            published,
            Some(false),
            "mid-deploy, the node still reported web converged on v1"
        );
    }

    /// #3116 (follow-up 2): one reconcile cycle deploys every app from one
    /// placement answer, in order. While `api`'s deploy runs, the leader
    /// hands `web` another version; when `web`'s turn comes, the node must
    /// not deploy the version the older answer named.
    #[tokio::test]
    async fn a_later_app_waits_for_the_fresher_answer_when_an_earlier_deploy_runs_long() {
        let app = |name: &str, image: &str| NodeAssignment {
            held: false,
            existing_volumes_only: false,
            name: name.into(),
            namespace: "default".into(),
            ordinals: vec![0],
            spec: spec_from_toml(&format!(
                "[app.{name}]\nimage = \"{image}\"\ncommand = [\"sleep\", \"60\"]"
            )),
        };
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![app("api", "api:v1"), app("web", "web:v2")],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let answers = leader.assignments.clone();
        let polls = leader.polls.clone();
        let outcome = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            let mut api = None;
            loop {
                match answer_housekeeping(received.recv().await.unwrap()) {
                    None => {}
                    Some(AgentCommand::AdoptedPlacementMatches { response, .. }) => {
                        let _ = response.send(false);
                    }
                    Some(AgentCommand::Deploy { config, events }) => {
                        let image = config
                            .app
                            .values()
                            .next()
                            .and_then(|spec| spec.image.clone());
                        if deployed_app(&config) == "web" {
                            return image;
                        }
                        // api's deploy runs long. Meanwhile the leader hands
                        // web v3, and the node polls again.
                        answers.lock().unwrap().apps[1] = app("web", "web:v3");
                        let seen = polls.load(std::sync::atomic::Ordering::SeqCst);
                        api = Some((events, seen));
                    }
                    _ => {}
                }
                if let Some((events, seen)) = &api
                    && polls.load(std::sync::atomic::Ordering::SeqCst) > *seen + 1
                {
                    let _ = events
                        .send(ApplyEvent::Complete {
                            created: 1,
                            instances: vec!["default__api-0".into()],
                        })
                        .await;
                    api = None;
                }
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        let deployed = outcome.expect("web was never deployed");
        assert_eq!(deployed.as_deref(), Some("web:v3"));
    }

    /// #2609: `web` ran ordinal 0 here, converged. The leader grows the
    /// share to ordinals 0 and 1 of the same version, the node can't take
    /// it in place, and its roll is refused for room (job work is making
    /// some, so the capacity retry is five seconds). Then the leader gives
    /// the share back to ordinal 0 alone.
    async fn refused_scale_up(held: bool, roll: RefusedRoll) -> RefusedScaleUp {
        let spec = spec_from_toml(SCALED_WEB);
        let assignment = |ordinals: Vec<u32>| NodeAssignments {
            apps: vec![NodeAssignment {
                held,
                existing_volumes_only: false,
                name: "web".into(),
                namespace: "default".into(),
                ordinals,
                spec: spec.clone(),
            }],
            ..Default::default()
        };
        let leader = ScriptedLeader::serve(assignment(vec![0, 1])).await;
        let (_, converged) = converged_web_share();
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let key = ("web".to_string(), "default".to_string());
        crate::cluster::applied::save(
            &checkpoint,
            &[(key.clone(), converged.clone())].into_iter().collect(),
        )
        .unwrap();
        let (commands, mut received) = mpsc::channel(8);
        // An ordinary failure would wait a minute; a capacity refusal by a
        // node making room retries after `CAPACITY_RETRY`.
        let reconciler = reconciler_with_backoff(
            leader.address,
            root.path(),
            commands,
            Duration::from_secs(2),
            crate::cluster::deploy_backoff::DeployBackoff::new(
                Duration::from_secs(60),
                Duration::from_secs(600),
            ),
        );
        let running = crate::bun::agent::InstanceStatus {
            id: "default__web-0".into(),
            app_name: "web".into(),
            namespace: "default".into(),
            state: "ready".into(),
            restart_count: 0,
            host_port: None,
            exit_code: None,
            pid: Some(42),
            runtime_unknown: false,
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        };
        // The ordinals of every deploy the node was asked for.
        let deploys = Arc::new(std::sync::Mutex::new(Vec::<Vec<u32>>::new()));
        let recorded = deploys.clone();
        let agent = tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                let command = match command {
                    AgentCommand::Status { response } => {
                        let _ = response.send(vec![running.clone()]);
                        continue;
                    }
                    AgentCommand::AdoptedPlacementMatches { response, .. } => {
                        let _ = response.send(false);
                        continue;
                    }
                    other => other,
                };
                let Some(AgentCommand::Deploy { config, events }) = answer_housekeeping(command)
                else {
                    continue;
                };
                let ordinals = config
                    .app
                    .values()
                    .next()
                    .and_then(|spec| spec.ordinals.clone())
                    .unwrap_or_default();
                recorded.lock().unwrap().push(ordinals);
                for event in roll.events() {
                    let _ = events.send(event).await;
                }
            }
        });
        let deployed = |count: usize| {
            let deploys = deploys.clone();
            async move {
                while deploys.lock().unwrap().len() < count {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        };
        tokio::time::timeout(RECONCILE_HANG_GUARD, deployed(1))
            .await
            .expect("the scale-up never deployed");
        let first_deploy = tokio::time::Instant::now();
        // The deploy settles once its stream closes.
        let settled = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                let entry = crate::cluster::applied::load(&checkpoint)
                    .unwrap()
                    .get(&key)
                    .cloned();
                if !matches!(entry, Some(AssignmentState::Pending)) {
                    return entry;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or(Some(AssignmentState::Pending));
        // The ordinary backoff retries a minute after the first deploy, so
        // a retry within 45 s of it can only be the capacity pace, however
        // busy the host (#2955).
        let retried_at_capacity_pace =
            tokio::time::timeout_at(first_deploy + Duration::from_secs(45), deployed(2))
                .await
                .is_ok();
        // Let the retry settle, then give the share back.
        tokio::time::sleep(Duration::from_millis(500)).await;
        leader.assign(assignment(vec![0]));
        let redeployed_the_old_share = leader
            .within_cycles(4, || {
                deploys
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|ordinals| ordinals == &[0])
            })
            .await;
        reconciler.abort();
        let _ = reconciler.await;
        agent.abort();
        leader.server.abort();
        RefusedScaleUp {
            settled,
            retried_at_capacity_pace,
            redeployed_the_old_share,
            rollout_failures: leader
                .rollout_failures
                .load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// The version `web` runs, as the checkpoint entry `state` records it.
    fn recorded_version(state: Option<&AssignmentState>) -> Option<String> {
        let Some(AssignmentState::Applied { fingerprint }) = state else {
            return None;
        };
        let spec = serde_json::from_str::<AppSpec>(fingerprint).ok()?;
        Some(crate::meat::deploy_types::rollout_fingerprint(&spec))
    }

    /// Assert what the reconciler did with a refused scale-up of the
    /// converged version: no rollout failure posted, the node converged on
    /// that version again, and the retry at the capacity pace. Returns what
    /// it saw.
    async fn assert_refused_scale_up_is_retried_not_reported(
        held: bool,
        roll: RefusedRoll,
    ) -> RefusedScaleUp {
        let (share, _) = converged_web_share();
        let seen = refused_scale_up(held, roll).await;
        assert_eq!(seen.rollout_failures, 0, "reported a rollout failure");
        assert_eq!(
            recorded_version(seen.settled.as_ref()),
            Some(crate::meat::deploy_types::rollout_fingerprint(&share)),
            "not converged on the version again: {:?}",
            seen.settled
        );
        assert!(
            seen.retried_at_capacity_pace,
            "not retried at the capacity pace"
        );
        seen
    }

    /// #2609 review: the reconciler itself, not just the helper. A refused
    /// scale-up of the converged version that rolled back posts no rollout
    /// failure, leaves the node converged on its old share and retries at
    /// the capacity pace. Given the old share back, it has nothing to do.
    #[tokio::test]
    async fn a_refused_scale_up_that_rolled_back_is_retried_not_reported() {
        let seen = assert_refused_scale_up_is_retried_not_reported(
            false,
            RefusedRoll::NothingStarted { rolled_back: true },
        )
        .await;
        assert_eq!(seen.settled, Some(converged_web_share().1));
        assert!(!seen.redeployed_the_old_share, "redeployed what it ran");
    }

    /// #2609 review: a halted abort (`auto_rollback = false`, or a restore
    /// that failed) of the converged version is no rollout failure either.
    /// It used to stay pending, and the retry of a pending entry reported
    /// the failure the first attempt didn't. The reconciler can't tell from
    /// a halt what the node kept, so the entry names the version without a
    /// share: no assignment matches it, and the old share redeploys.
    #[tokio::test]
    async fn a_refused_scale_up_that_halted_is_retried_not_reported() {
        let seen = assert_refused_scale_up_is_retried_not_reported(
            false,
            RefusedRoll::NothingStarted { rolled_back: false },
        )
        .await;
        assert!(
            seen.redeployed_the_old_share,
            "the old share never redeployed"
        );
    }

    /// #2609 re-review: a halt can keep a healthy replacement beside the
    /// old instance. Recording the old share as converged meant the leader
    /// giving that share back matched the record, and the leftover replica
    /// was never retired. The node must deploy the old share again.
    #[tokio::test]
    async fn a_halt_that_kept_a_replacement_redeploys_the_old_share() {
        let seen =
            assert_refused_scale_up_is_retried_not_reported(false, RefusedRoll::OneHealthyKept)
                .await;
        assert_ne!(seen.settled, Some(converged_web_share().1));
        assert!(
            seen.redeployed_the_old_share,
            "the leftover replacement would never retire"
        );
    }

    /// #2609 review: a held assignment retries only from a converged entry,
    /// so a pending one would never be tried again.
    #[tokio::test]
    async fn a_held_refused_scale_up_that_rolled_back_is_retried_not_reported() {
        assert_refused_scale_up_is_retried_not_reported(
            true,
            RefusedRoll::NothingStarted { rolled_back: true },
        )
        .await;
    }

    /// #2609 review: as above, for held assignments whose abort halted,
    /// with or without a replacement kept.
    #[tokio::test]
    async fn a_held_refused_scale_up_that_halted_is_retried_not_reported() {
        for roll in [
            RefusedRoll::NothingStarted { rolled_back: false },
            RefusedRoll::OneHealthyKept,
        ] {
            let seen = assert_refused_scale_up_is_retried_not_reported(true, roll).await;
            assert!(seen.redeployed_the_old_share, "{roll:?}");
        }
    }

    /// What a node did with `web`, held on v1 (#692), after a restart:
    /// the checkpoint holds `entry`, and the agent runs `running` instances
    /// of `web`. Returns the image of every deploy it was asked for.
    async fn held_share_after_restart(entry: AssignmentState, running: usize) -> Vec<String> {
        // The leader holds the app on v1: its v2 rollout failed.
        let held = spec_from_toml(SCALED_WEB);
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![NodeAssignment {
                held: true,
                existing_volumes_only: false,
                name: "web".into(),
                namespace: "default".into(),
                ordinals: vec![0, 1],
                spec: held,
            }],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let key = ("web".to_string(), "default".to_string());
        crate::cluster::applied::save(&checkpoint, &[(key, entry)].into_iter().collect()).unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let statuses: Vec<_> = (0..running)
            .map(|ordinal| crate::bun::agent::InstanceStatus {
                id: format!("default__web-{ordinal}"),
                app_name: "web".into(),
                namespace: "default".into(),
                state: "ready".into(),
                restart_count: 0,
                host_port: None,
                exit_code: None,
                pid: Some(42),
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: None,
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            })
            .collect();
        let deploys = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = deploys.clone();
        let agent = tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                let command = match command {
                    AgentCommand::Status { response } => {
                        let _ = response.send(statuses.clone());
                        continue;
                    }
                    AgentCommand::AdoptedPlacementMatches { response, .. } => {
                        let _ = response.send(false);
                        continue;
                    }
                    other => other,
                };
                let Some(AgentCommand::Deploy { config, events }) = answer_housekeeping(command)
                else {
                    continue;
                };
                let image = config
                    .app
                    .values()
                    .next()
                    .and_then(|spec| spec.image.clone())
                    .unwrap_or_default();
                recorded.lock().unwrap().push(image);
                drop(events);
            }
        });
        leader
            .within_cycles(4, || !deploys.lock().unwrap().is_empty())
            .await;
        reconciler.abort();
        let _ = reconciler.await;
        agent.abort();
        leader.server.abort();
        deploys.lock().unwrap().clone()
    }

    /// `web`'s full share of v1, as the checkpoint records a node converged
    /// on it.
    fn converged_on_v1() -> AssignmentState {
        let mut share = spec_from_toml(SCALED_WEB);
        share.replicas = Replicas::Fixed(2);
        share.ordinals = Some(vec![0, 1]);
        AssignmentState::Applied {
            fingerprint: serde_json::to_string(&share).unwrap(),
        }
    }

    /// #2700: an app held on v1 after its v2 rollout failed ran both
    /// replicas here. The node was powered off and came back with neither.
    /// It must start them again, on v1, not wait for `relish rollback`.
    #[tokio::test]
    async fn a_held_app_restarts_the_share_a_power_off_lost() {
        let deployed = held_share_after_restart(converged_on_v1(), 0).await;
        assert_eq!(deployed.first().map(String::as_str), Some("app:v1"));
    }

    /// As above, for a node that went down mid-deploy: the checkpoint says
    /// pending, and nothing runs.
    #[tokio::test]
    async fn a_held_app_restarts_a_pending_share_with_nothing_running() {
        let deployed = held_share_after_restart(AssignmentState::Pending, 0).await;
        assert_eq!(deployed.first().map(String::as_str), Some("app:v1"));
    }

    /// A pending entry with instances still running is a deploy that halted
    /// part-way, maybe on a newer version: a held assignment leaves it as it
    /// is (#692).
    #[tokio::test]
    async fn a_held_app_leaves_a_pending_share_that_still_runs() {
        let deployed = held_share_after_restart(AssignmentState::Pending, 1).await;
        assert!(deployed.is_empty(), "deployed over it: {deployed:?}");
    }

    /// V02 (#251 follow-up): a placement that had left this node waited for
    /// every deploy of the same cycle, each allowed five minutes, before it
    /// was retired. Retirements now run first: they only cover placements
    /// already gone from this node, so nothing loses availability.
    #[tokio::test]
    async fn a_retirement_due_at_the_start_of_a_cycle_does_not_wait_for_its_deploys() {
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![assigned("slow", "default", SLOW_APP)],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        crate::cluster::applied::save(
            &checkpoint,
            &[(
                ("departed".to_string(), "default".to_string()),
                AssignmentState::Pending,
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);

        // The deploy never reaches a terminal event while the test runs. A
        // retirement behind it would wait the deploy's five minutes, so the
        // hang guard still tells the two apart on a busy host (#2955).
        let mut held_deploys = Vec::new();
        let mut order = Vec::new();
        let observed = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                let Some(command) = answer_housekeeping(received.recv().await.unwrap()) else {
                    continue;
                };
                match command {
                    AgentCommand::Deploy { config, events } => {
                        order.push(format!("deploy {}", deployed_app(&config)));
                        held_deploys.push(events);
                    }
                    AgentCommand::Retire {
                        app_name, response, ..
                    } => {
                        order.push(format!("retire {app_name}"));
                        let _ = response.send(Ok(()));
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await;
        let retired = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            while crate::cluster::applied::load(&checkpoint)
                .unwrap()
                .keys()
                .any(|(name, _)| name == "departed")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        leader.server.abort();

        assert!(
            observed.is_ok(),
            "the retirement waited behind a deploy: {order:?}"
        );
        assert_eq!(order.first().map(String::as_str), Some("retire departed"));
        assert!(retired.is_ok(), "the retirement was never recorded");
    }

    /// #309: the leader commits an app's placement and its catalogue
    /// allocation in separate council writes. When the catalogue write stalls
    /// or is refused ("endpoint publication generation changed") the node's
    /// answer places the app but its catalogue doesn't name the service yet.
    /// The agent then refuses the deploy with "local service requires its
    /// committed cluster allocation" and the app backs off. The reconciler
    /// now waits for the allocation instead of spending a deploy on it.
    #[tokio::test]
    async fn a_placement_waits_for_its_committed_allocation_before_deploying() {
        const WEB: &str =
            "[app.web]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]\nport = 8080";
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![assigned("web", "default", WEB)],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let deploys = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = deploys.clone();
        let agent = tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                // An enrolled consumer, which registers services only at
                // their committed allocation.
                if let AgentCommand::SyncClusterConsumer { response, .. } = command {
                    let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                        published: true,
                        receipts: vec![],
                        requires_allocations: true,
                    }));
                    continue;
                }
                let Some(command) = answer_housekeeping(command) else {
                    continue;
                };
                if let AgentCommand::Deploy { events, .. } = command {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = events
                        .send(ApplyEvent::Error {
                            status: None,
                            message: "cluster discovery publication failed: local service \
                                      requires its committed cluster allocation"
                                .into(),
                        })
                        .await;
                }
            }
        });

        // Two full reconcile cycles with the allocation still missing: the
        // third poll starts after the second cycle ended, however long the
        // host made it (#2955).
        leader.within_cycles(3, || false).await;
        let early = deploys.load(std::sync::atomic::Ordering::SeqCst);

        let service = crate::onion::service_id::ServiceId::new("default", "web");
        let catalog = crate::onion::catalog::EndpointCatalog::new()
            .reconcile(vec![(service, 8080, vec![])])
            .unwrap();
        leader.assign(NodeAssignments {
            apps: vec![assigned("web", "default", WEB)],
            endpoint_generation: 1,
            endpoint_catalog: catalog,
            ..Default::default()
        });
        let deployed = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            while deploys.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        agent.abort();
        leader.server.abort();

        assert_eq!(
            early, 0,
            "deployed before the catalogue allocated the service"
        );
        assert!(
            deployed.is_ok(),
            "never deployed once the allocation arrived"
        );
    }

    /// An agent without discovery ownership allocates services locally, so
    /// its placements never wait for a catalogue that may not come (the
    /// cluster tests run workers like this, with no scheduler on the leader).
    #[tokio::test]
    async fn a_placement_deploys_at_once_when_the_agent_allocates_locally() {
        const WEB: &str =
            "[app.web]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]\nport = 8080";
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![assigned("web", "default", WEB)],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);
        let deployed = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                let Some(command) = answer_housekeeping(received.recv().await.unwrap()) else {
                    continue;
                };
                if matches!(command, AgentCommand::Deploy { .. }) {
                    break;
                }
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        leader.server.abort();
        assert!(deployed.is_ok(), "waited for an allocation it doesn't need");
    }

    /// A lease released while this node is still waiting on a deploy retires
    /// within its own bound, not after the deploy: the reconciler keeps
    /// polling while it waits, and retires what those polls say has left.
    #[tokio::test]
    async fn a_released_lease_retires_while_a_deploy_is_still_in_flight() {
        const LEASED_APP: &str = "[app.web]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]";
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![
                assigned("slow", "default", SLOW_APP),
                assigned("web", "rbtest-run1", LEASED_APP),
            ],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        crate::cluster::applied::save(
            &checkpoint,
            &[(
                ("web".to_string(), "rbtest-run1".to_string()),
                AssignmentState::Pending,
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);

        let mut held_deploys = Vec::new();
        let mut released_at = None;
        // The deploy is held for good, so a retirement queued behind it never
        // comes: hang guards only (#2955).
        let retired = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                let Some(command) = answer_housekeeping(received.recv().await.unwrap()) else {
                    continue;
                };
                match command {
                    AgentCommand::Deploy { config, events } => {
                        assert_eq!(deployed_app(&config), "slow", "only slow may deploy");
                        held_deploys.push(events);
                        // The test run ends and releases its lease.
                        leader.assign(NodeAssignments {
                            apps: vec![assigned("slow", "default", SLOW_APP)],
                            retirements: vec![
                                serde_json::from_value(serde_json::json!({
                                    "lease_id": "run1",
                                    "placement": {
                                        "app_id": {"name": "web", "namespace": "rbtest-run1"},
                                        "node_id": "worker"
                                    }
                                }))
                                .unwrap(),
                            ],
                            ..Default::default()
                        });
                        released_at = Some(std::time::Instant::now());
                    }
                    AgentCommand::RetireTestResources {
                        app_name,
                        namespace,
                        response,
                    } => {
                        assert_eq!(
                            (app_name.as_str(), namespace.as_str()),
                            ("web", "rbtest-run1")
                        );
                        let _ = response.send(Ok(()));
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await;
        let acknowledged = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            while leader.acknowledged() == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let elapsed = released_at.map(|at| at.elapsed());
        reconciler.abort();
        let _ = reconciler.await;
        leader.server.abort();

        assert!(
            retired.is_ok(),
            "the lease retirement waited behind the deploy"
        );
        assert!(
            acknowledged.is_ok(),
            "the lease retirement was never acknowledged"
        );
        assert!(
            !held_deploys.is_empty() && held_deploys.iter().all(|events| !events.is_closed()),
            "the deploy must still be in flight when the lease retires"
        );
        let elapsed = elapsed.unwrap();
        assert!(
            elapsed < lease_retirement_bound(Duration::from_secs(2)),
            "lease cleanup took {elapsed:?}"
        );
    }

    /// Retiring while a deploy is in flight must still leave one writer per
    /// app. A volume app replaced on this node (stop-first, #267) that then
    /// leaves the node is retired only once its own deploy has finished, and
    /// its return is deployed only once that retirement has answered.
    #[tokio::test]
    async fn a_volume_app_never_has_a_deploy_and_a_retirement_outstanding_at_once() {
        const VOLUME_APP: &str = "[app.db]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]\n\
                                  [[app.db.volumes]]\npath = \"/data\"\nsize = \"1Gi\"";
        const VOLUME_APP_V2: &str = "[app.db]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"61\"]\n\
                                     [[app.db.volumes]]\npath = \"/data\"\nsize = \"1Gi\"";
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![assigned("db", "default", VOLUME_APP)],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);

        // The one mutation of `db` the stand-in agent is carrying out.
        let writer: Arc<std::sync::Mutex<Option<&'static str>>> =
            Arc::new(std::sync::Mutex::new(None));
        let mut history = Vec::new();
        // A hang guard: the app comes back or never does (#2955).
        let finished = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                let Some(command) = answer_housekeeping(received.recv().await.unwrap()) else {
                    continue;
                };
                match command {
                    AgentCommand::Deploy { config, events } => {
                        assert_eq!(deployed_app(&config), "db");
                        let outstanding = *writer.lock().unwrap();
                        assert_eq!(outstanding, None, "a deploy overlapped a {outstanding:?}");
                        history.push("deploy");
                        if history.len() > 1 {
                            break;
                        }
                        *writer.lock().unwrap() = Some("deploy");
                        // The app leaves this node while its deploy runs,
                        // for longer than one reconcile interval.
                        leader.assign(NodeAssignments::default());
                        let writer = writer.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(RECONCILE_INTERVAL + Duration::from_millis(500))
                                .await;
                            *writer.lock().unwrap() = None;
                            let _ = events
                                .send(ApplyEvent::Complete {
                                    created: 1,
                                    instances: vec!["default__db-0".into()],
                                })
                                .await;
                        });
                    }
                    AgentCommand::Retire {
                        app_name, response, ..
                    } => {
                        assert_eq!(app_name, "db");
                        let outstanding = *writer.lock().unwrap();
                        assert_eq!(
                            outstanding, None,
                            "a retirement overlapped a {outstanding:?}"
                        );
                        history.push("retire");
                        *writer.lock().unwrap() = Some("retirement");
                        // The app comes back, changed, while its stop runs.
                        leader.assign(NodeAssignments {
                            apps: vec![assigned("db", "default", VOLUME_APP_V2)],
                            ..Default::default()
                        });
                        let writer = writer.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            *writer.lock().unwrap() = None;
                            let _ = response.send(Ok(()));
                        });
                    }
                    _ => {}
                }
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        leader.server.abort();

        assert!(finished.is_ok(), "the app never came back: {history:?}");
        assert_eq!(history, ["deploy", "retire", "deploy"]);
    }

    /// A poll taken while a deploy runs can withdraw a placement the cycle
    /// was still going to deploy. Deploying it from the older answer would
    /// start a volume app on a node the leader has already moved it from.
    #[tokio::test]
    async fn a_placement_withdrawn_while_a_deploy_runs_is_not_deployed_from_the_older_answer() {
        const MOVED_APP: &str = "[app.db]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]\n\
                                 [[app.db.volumes]]\npath = \"/data\"\nsize = \"1Gi\"";
        let leader = ScriptedLeader::serve(NodeAssignments {
            apps: vec![
                assigned("slow", "default", SLOW_APP),
                assigned("db", "default", MOVED_APP),
            ],
            ..Default::default()
        })
        .await;
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(leader.address, root.path(), commands);

        let mut deployed = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(3) + RECONCILE_INTERVAL * 2, async {
            loop {
                let Some(command) = answer_housekeeping(received.recv().await.unwrap()) else {
                    continue;
                };
                let AgentCommand::Deploy { config, events } = command else {
                    continue;
                };
                let app = deployed_app(&config);
                deployed.push(app.clone());
                if app != "slow" {
                    continue;
                }
                leader.assign(NodeAssignments {
                    apps: vec![assigned("slow", "default", SLOW_APP)],
                    ..Default::default()
                });
                tokio::spawn(async move {
                    tokio::time::sleep(RECONCILE_INTERVAL + Duration::from_millis(500)).await;
                    let _ = events
                        .send(ApplyEvent::Complete {
                            created: 1,
                            instances: vec!["default__slow-0".into()],
                        })
                        .await;
                });
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        leader.server.abort();

        assert_eq!(deployed, ["slow"], "a withdrawn placement was deployed");
    }

    /// V02 soak (final tier, setup): after every node's agent restarted, the
    /// leader briefly moved `frontend` off node 2 and then placed it back with
    /// the same spec. The retirement in between stopped the replica but could
    /// not release its address yet ("other nodes have not yet confirmed the
    /// endpoint's withdrawal"), so the replica stayed stopped. The checkpoint
    /// still said the assignment was applied, so the returning placement was
    /// skipped as already converged, and the app ran 2 of 3 replicas for good.
    #[tokio::test]
    async fn a_placement_returning_after_a_failed_retirement_is_deployed_again() {
        let spec = spec_from_toml("[app.web]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]");
        let assignment = NodeAssignment {
            held: false,
            existing_volumes_only: false,
            name: "web".into(),
            namespace: "default".into(),
            ordinals: vec![0],
            spec: spec.clone(),
        };
        let mut applied_spec = spec;
        applied_spec.replicas = Replicas::Fixed(1);
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        crate::cluster::applied::save(
            &checkpoint,
            &[(
                ("web".to_string(), "default".to_string()),
                AssignmentState::Applied {
                    fingerprint: serde_json::to_string(&applied_spec).unwrap(),
                },
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();

        // The leader withdraws the assignment until the node has tried to
        // retire it, then hands the identical assignment back.
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let serve_returned = returned.clone();
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(move || {
                let returned = serve_returned.load(std::sync::atomic::Ordering::SeqCst);
                let assignment = assignment.clone();
                async move {
                    axum::Json(NodeAssignments {
                        apps: if returned { vec![assignment] } else { vec![] },
                        ..Default::default()
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(address, root.path(), commands);

        // A hang guard: the redeploy comes or never does (#2955).
        let redeployed = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                match received.recv().await.unwrap() {
                    AgentCommand::Status { response } => {
                        // The replica runs when the restarted reconciler checks.
                        let _ = response.send(vec![crate::bun::agent::InstanceStatus {
                            id: "default__web-0".into(),
                            app_name: "web".into(),
                            namespace: "default".into(),
                            state: "ready".into(),
                            restart_count: 0,
                            host_port: Some(30000),
                            exit_code: None,
                            pid: Some(1),
                            runtime_unknown: false,
                            status_age_ms: None,
                            age_seconds: None,
                            image: None,
                            data_on_node: false,
                            sidecars: Vec::new(),
                            reason: None,
                            health: None,
                            runtime_state: None,
                        }]);
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                    }
                    AgentCommand::Retire { response, .. } => {
                        // The stop went through; the address release did not.
                        returned.store(true, std::sync::atomic::Ordering::SeqCst);
                        let _ = response.send(Err(crate::bun::BunError::ProducerReleasePending {
                            instance_id: crate::grill::InstanceId("default__web-0".into()),
                            reason: "other nodes have not yet confirmed the endpoint's withdrawal",
                        }));
                    }
                    AgentCommand::Deploy { .. } => break,
                    _ => {}
                }
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        server.abort();
        let _ = server.await;
        assert!(
            redeployed.is_ok(),
            "the returning placement was skipped as already converged"
        );
    }

    #[tokio::test]
    async fn placement_deployment_waits_for_confirmed_cluster_publication() {
        let root = crate::process_scratch::ScratchDir::new();
        let assignments = NodeAssignments {
            endpoint_generation: 7,
            apps: vec![NodeAssignment {
                held: false,
                existing_volumes_only: false,
                name: "web".into(),
                namespace: "default".into(),
                ordinals: vec![0],
                spec: spec_from_toml(
                    "[app.web]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]",
                ),
            }],
            ..Default::default()
        };
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(move || {
                let assignments = assignments.clone();
                async move { axum::Json(assignments) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(address, root.path(), commands);
        let pending = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                match received.recv().await.unwrap() {
                    command @ AgentCommand::SyncClusterConsumer { .. } => break command,
                    AgentCommand::Status { response } => {
                        response.send(vec![]).unwrap();
                    }
                    AgentCommand::Deploy { .. } => {
                        panic!("deployment preceded cluster publication")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), received.recv())
                .await
                .is_err(),
            "queueing publication allowed deployment before its result"
        );
        let AgentCommand::SyncClusterConsumer {
            generation,
            response,
            ..
        } = pending
        else {
            unreachable!()
        };
        assert_eq!(generation, 7);
        response
            .send(Err(crate::bun::BunError::ClusterPublication(
                "injected refusal".into(),
            )))
            .unwrap();
        for accept in [false, true] {
            let response = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
                loop {
                    match received.recv().await.unwrap() {
                        AgentCommand::SyncClusterConsumer { response, .. } => break response,
                        AgentCommand::Status { response } => {
                            response.send(vec![]).unwrap();
                        }
                        AgentCommand::Deploy { .. } => {
                            panic!("deployment bypassed refused or lost publication")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            if accept {
                response
                    .send(Ok(crate::bun::agent::ConsumerUpdate {
                        published: true,
                        receipts: vec![],
                        requires_allocations: false,
                    }))
                    .unwrap();
            } else {
                drop(response);
            }
        }
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                match received.recv().await.unwrap() {
                    AgentCommand::Deploy { .. } => break,
                    AgentCommand::Status { response } => {
                        response.send(vec![]).unwrap();
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        reconciler.abort();
        let _ = reconciler.await;
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn pending_deployment_does_not_block_consumer_updates() {
        let root = crate::process_scratch::ScratchDir::new();
        let assignments = NodeAssignments {
            endpoint_generation: 7,
            apps: vec![NodeAssignment {
                held: false,
                existing_volumes_only: false,
                name: "web".into(),
                namespace: "default".into(),
                ordinals: vec![0],
                spec: spec_from_toml(
                    "[app.web]\nimage = \"app:v1\"\ncommand = [\"sleep\", \"60\"]",
                ),
            }],
            ..Default::default()
        };
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(move || {
                let assignments = assignments.clone();
                async move { axum::Json(assignments) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(address, root.path(), commands);
        let mut deployment = None;
        let outcome = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                match received.recv().await.unwrap() {
                    AgentCommand::Status { response } => {
                        response.send(vec![]).unwrap();
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        response
                            .send(Ok(crate::bun::agent::ConsumerUpdate {
                                published: deployment.is_none(),
                                receipts: vec![],
                                requires_allocations: false,
                            }))
                            .unwrap();
                        if deployment.is_some() {
                            break;
                        }
                    }
                    AgentCommand::Deploy { events, .. } => {
                        assert!(
                            deployment.is_none(),
                            "duplicate deployment while original is pending"
                        );
                        deployment = Some(events);
                    }
                    AgentCommand::AdoptedPlacementMatches { response, .. } => {
                        let _ = response.send(false);
                    }
                    AgentCommand::RecordConvergedRollouts { .. } => {}
                    // The standby worker looks for cuts once (#3368).
                    AgentCommand::VolumesDir { .. } => {}
                    _ => panic!("unexpected command"),
                }
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        server.abort();
        let _ = server.await;
        assert!(
            outcome.is_ok(),
            "pending deployment starved consumer updates"
        );
    }

    #[test]
    fn placements_require_publication_generation_and_withdrawal_instructions() {
        for field in [
            "endpoint_generation",
            "endpoint_withdrawals",
            "endpoint_catalog",
        ] {
            let mut wire = serde_json::to_value(NodeAssignments::default()).unwrap();
            wire.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<NodeAssignments>(wire).is_err(),
                "missing {field} must not be interpreted as an empty/current publication"
            );
        }
    }

    #[tokio::test]
    async fn leased_retirement_without_a_journal_waits_for_runtime_and_persistence() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let acknowledgements = Arc::new(AtomicUsize::new(0));
        let retirement = serde_json::json!({
            "lease_id": "run1",
            "placement": {"app_id": {"name": "web", "namespace": "rbtest-run1"}, "node_id": "worker"}
        });
        let expected = retirement.clone();
        let (ack_tx, mut ack_rx) = mpsc::channel(1);
        let count = acknowledgements.clone();
        let persisted = checkpoint.clone();
        let router = axum::Router::new()
            .route(
                "/v1/placements/worker",
                axum::routing::get(move || {
                    let retirement = retirement.clone();
                    async move {
                        axum::Json(NodeAssignments {
                            retirements: vec![serde_json::from_value(retirement).unwrap()],
                            ..NodeAssignments::default()
                        })
                    }
                }),
            )
            .route(
                "/v1/test/leases/retired",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let expected = expected.clone();
                    let checkpoint = persisted.clone();
                    let count = count.clone();
                    let ack_tx = ack_tx.clone();
                    async move {
                        assert_eq!(body, expected);
                        assert!(
                            crate::cluster::applied::load(&checkpoint)
                                .unwrap()
                                .is_empty()
                        );
                        count.fetch_add(1, Ordering::SeqCst);
                        ack_tx.send(()).await.unwrap();
                        axum::http::StatusCode::NO_CONTENT
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(address, root.path(), commands);
        let mut attempts = 0;
        // A hang guard: four reconcile passes take a few seconds on a quiet
        // host, and the test fails only if the acknowledgement never comes.
        // Under nextest's 60 s kill, so a hang fails with its own message
        // (#2801).
        let outcome = tokio::time::timeout(Duration::from_secs(50), async {
            loop {
                tokio::select! {
                    _ = ack_rx.recv() => break,
                    command = received.recv() => match command.unwrap() {
                        AgentCommand::Status { response } => { response.send(vec![]).unwrap(); }
                        AgentCommand::SyncClusterConsumer { response, .. } => { let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate { published: true, receipts: vec![], requires_allocations: false })); }
                        AgentCommand::RetireTestResources { app_name, namespace, response } => {
                            assert_eq!((app_name.as_str(), namespace.as_str()), ("web", "rbtest-run1"));
                            assert_eq!(acknowledgements.load(Ordering::SeqCst), 0);
                            attempts += 1;
                            match attempts {
                                1 => drop(response),
                                2 => { response.send(Err(crate::bun::BunError::RetirementState {
                                    instance_id: crate::grill::InstanceId("web-0".into()),
                                    reason: "injected runtime uncertainty".into(),
                                })).unwrap(); }
                                3 => {
                                    std::fs::remove_file(&checkpoint).unwrap();
                                    std::fs::create_dir(&checkpoint).unwrap();
                                    response.send(Ok(())).unwrap();
                                }
                                4 => {
                                    std::fs::remove_dir(&checkpoint).unwrap();
                                    response.send(Ok(())).unwrap();
                                }
                                _ => panic!("retirement did not complete after repair"),
                            }
                        }
                        AgentCommand::RecordConvergedRollouts { .. } => {}
                        // The standby worker looks for cuts once (#3368).
                        AgentCommand::VolumesDir { .. } => {}
                        _ => panic!("unexpected mutation during retirement"),
                    }
                }
            }
        }).await;
        reconciler.abort();
        let _ = reconciler.await;
        server.abort();
        let _ = server.await;
        assert!(
            outcome.is_ok(),
            "retirement instruction was ignored or acknowledged before confirmation"
        );
        assert_eq!(attempts, 4);
        assert_eq!(acknowledgements.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reconciliation_retries_a_stalled_placement_response_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (requests, mut observed) = mpsc::channel(4);
        let server = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let requests = requests.clone();
                connections.spawn(async move {
                    let mut request = [0; 4096];
                    assert!(socket.read(&mut request).await.unwrap() > 0);
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n{").await.unwrap();
                    requests.send(()).await.unwrap();
                    std::future::pending::<()>().await;
                });
            }
        });
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(address, root.path(), commands);
        let AgentCommand::Status { response } = received.recv().await.unwrap() else {
            panic!("expected recovery inventory");
        };
        response.send(vec![]).unwrap();
        // Hang guards: the polls come or never do (#2955).
        tokio::time::timeout(RECONCILE_HANG_GUARD, observed.recv())
            .await
            .unwrap()
            .unwrap();
        let retried = tokio::time::timeout(RECONCILE_HANG_GUARD, observed.recv()).await;
        reconciler.abort();
        let _ = reconciler.await;
        server.abort();
        let _ = server.await;
        assert!(
            retried.is_ok(),
            "a stalled body prevented the next placement poll"
        );
    }

    #[tokio::test]
    async fn reconciliation_retires_other_owners_after_an_agent_reply_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(|| async { axum::Json(NodeAssignments::default()) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let blocked = ("a-stalled".into(), "default".into());
        let ready = ("b-ready".into(), "default".into());
        crate::cluster::applied::save(
            &checkpoint,
            &BTreeMap::from([
                (blocked.clone(), AssignmentState::Pending),
                (ready.clone(), AssignmentState::Pending),
            ]),
        )
        .unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let reconciler = reconciler_for_deadline_test(address, root.path(), commands);
        let mut withheld = None;
        // A hang guard: the cycle moves on or never does (#2955).
        let progressed = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                match received.recv().await.unwrap() {
                    AgentCommand::Status { response } => {
                        response.send(vec![]).unwrap();
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                    }
                    AgentCommand::Retire {
                        app_name, response, ..
                    } if app_name == blocked.0 => {
                        withheld = Some(response);
                    }
                    AgentCommand::Retire {
                        app_name, response, ..
                    } => {
                        assert_eq!(app_name, ready.0);
                        response.send(Ok(())).unwrap();
                        break;
                    }
                    _ => {}
                }
            }
            loop {
                let owned = crate::cluster::applied::load(&checkpoint).unwrap();
                assert!(owned.contains_key(&blocked));
                if !owned.contains_key(&ready) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        reconciler.abort();
        let _ = reconciler.await;
        server.abort();
        let _ = server.await;
        drop(withheld);
        assert!(
            progressed.is_ok(),
            "a stalled retirement blocked other owned resources"
        );
    }

    #[tokio::test]
    async fn a_failed_deploy_is_not_retried_on_the_next_poll() {
        // V02 bug 3: a failing app was redeployed on every 2 s poll.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let assignments = NodeAssignments {
            apps: vec![NodeAssignment {
                held: false,
                existing_volumes_only: false,
                name: "broken".into(),
                namespace: "default".into(),
                ordinals: vec![0],
                spec: spec_from_toml(
                    r#"[app.broken]
image = "app:v1"
command = ["false"]
"#,
                ),
            }],
            ..NodeAssignments::default()
        };
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(move || {
                let assignments = assignments.clone();
                async move { axum::Json(assignments) }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (_metrics, metrics_rx) = watch::channel(openraft::RaftMetrics::new_initial(1));
        let (_directory, directory_rx) = watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: address,
                reporting_address: address,
            }),
            ..Default::default()
        });
        let root = crate::process_scratch::ScratchDir::new();
        let (commands, mut received) = mpsc::channel(8);
        let shutdown = CancellationToken::new();
        let reconciler = spawn_placement_reconciler(
            "worker".into(),
            metrics_rx,
            directory_rx,
            0,
            None,
            commands,
            shutdown.clone(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(root.path().to_path_buf()),
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            None,
        );
        // Watch two more polls after the first deploy: the next poll of the
        // old code redeployed, and the backoff holds off for a minute. The
        // polls count the cycles, so a busy host can't end the watch before
        // the first deploy (#2955).
        let mut deploys = Vec::new();
        let mut polls_since_deploy = 0;
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            while let Some(command) = received.recv().await {
                match command {
                    AgentCommand::Status { response } => {
                        let _ = response.send(vec![]);
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                        if !deploys.is_empty() {
                            polls_since_deploy += 1;
                            if polls_since_deploy > 2 {
                                break;
                            }
                        }
                    }
                    AgentCommand::Deploy { events, .. } => {
                        deploys.push(std::time::Instant::now());
                        let _ = events
                            .send(ApplyEvent::Error {
                                status: None,
                                message: "replacement exited before its identity was recorded"
                                    .into(),
                            })
                            .await;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the reconciler stopped polling");
        shutdown.cancel();
        reconciler.await.unwrap();
        server.abort();
        assert_eq!(
            deploys.len(),
            1,
            "a failed deploy was retried before its backoff elapsed"
        );
    }

    /// PR #267: a Bun upgraded between queueing the writer's deploy and
    /// recording it applied came back to a pending placement whose instances
    /// it had adopted, and rolled them anyway. When the agent says its adopted
    /// instances already run the placement, the reconciler records it applied
    /// and sends no deploy.
    #[tokio::test]
    async fn pending_placement_run_by_adopted_instances_is_recorded_without_a_redeploy() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let assignments = NodeAssignments {
            apps: vec![NodeAssignment {
                held: false,
                existing_volumes_only: false,
                name: "writer".into(),
                namespace: "default".into(),
                ordinals: vec![0],
                spec: spec_from_toml(
                    r#"[app.writer]
image = "busybox:latest"
"#,
                ),
            }],
            ..NodeAssignments::default()
        };
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(move || {
                let assignments = assignments.clone();
                async move { axum::Json(assignments) }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (_metrics, metrics_rx) = watch::channel(openraft::RaftMetrics::new_initial(1));
        let (_directory, directory_rx) = watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: address,
                reporting_address: address,
            }),
            ..Default::default()
        });
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let key = ("writer".to_string(), "default".to_string());
        crate::cluster::applied::save(
            &checkpoint,
            &AppliedMap::from([(key.clone(), AssignmentState::Pending)]),
        )
        .unwrap();
        let (commands, mut received) = mpsc::channel(8);
        let shutdown = CancellationToken::new();
        let reconciler = spawn_placement_reconciler(
            "worker".into(),
            metrics_rx,
            directory_rx,
            0,
            None,
            commands,
            shutdown.clone(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(root.path().to_path_buf()),
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            None,
        );
        let running = crate::bun::agent::InstanceStatus {
            id: "default__writer-0".into(),
            app_name: "writer".into(),
            namespace: "default".into(),
            state: "ready".into(),
            restart_count: 0,
            host_port: None,
            exit_code: None,
            pid: Some(42),
            runtime_unknown: false,
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        };
        // Watch two more polls after the agent was asked: a redeploy would
        // follow the question in the same cycle (#2955).
        let mut asked = Vec::new();
        let mut deploys = 0;
        let mut polls_since_asked = 0;
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            while let Some(command) = received.recv().await {
                match command {
                    AgentCommand::Status { response } => {
                        let _ = response.send(vec![running.clone()]);
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                        if !asked.is_empty() {
                            polls_since_asked += 1;
                            if polls_since_asked > 2 {
                                break;
                            }
                        }
                    }
                    AgentCommand::AdoptedPlacementMatches {
                        app_name,
                        spec,
                        response,
                        ..
                    } => {
                        asked.push((app_name, spec.replicas));
                        let _ = response.send(true);
                    }
                    AgentCommand::Deploy { .. } => deploys += 1,
                    _ => {}
                }
            }
        })
        .await
        .expect("the reconciler stopped polling");
        shutdown.cancel();
        reconciler.await.unwrap();
        server.abort();
        assert_eq!(
            deploys, 0,
            "adopted instances that run the placement were redeployed"
        );
        assert_eq!(
            asked.first(),
            Some(&("writer".to_string(), Replicas::Fixed(1)))
        );
        let saved = crate::cluster::applied::load(&checkpoint).unwrap();
        assert!(
            matches!(saved.get(&key), Some(AssignmentState::Applied { .. })),
            "{saved:?}"
        );
    }

    #[tokio::test]
    async fn placement_ownership_is_durable_before_deployment_is_queued() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let root = crate::process_scratch::ScratchDir::new();
        let checkpoint = crate::cluster::applied::checkpoint_path(root.path());
        let refuse_next_write = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let refusal = Arc::clone(&refuse_next_write);
        let journal = checkpoint.clone();
        let assignments = NodeAssignments {
            apps: vec![NodeAssignment {
                held: false,
                existing_volumes_only: false,
                name: "interrupted".into(),
                namespace: "rbtest-interrupted".into(),
                ordinals: vec![0],
                spec: spec_from_toml(
                    r#"[app.interrupted]
image = "app:v1"
command = ["sleep", "60"]
namespace = "rbtest-interrupted"
"#,
                ),
            }],
            ..NodeAssignments::default()
        };
        let initial = assignments.clone();
        let assignments = Arc::new(tokio::sync::RwLock::new(assignments));
        let served = Arc::clone(&assignments);
        let router = axum::Router::new().route(
            "/v1/placements/worker",
            axum::routing::get(move || {
                let served = Arc::clone(&served);
                let refusal = Arc::clone(&refusal);
                let journal = journal.clone();
                async move {
                    if refusal.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        tokio::fs::remove_file(&journal).await.unwrap();
                        tokio::fs::create_dir(&journal).await.unwrap();
                    }
                    axum::Json(served.read().await.clone())
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (_metrics, metrics_rx) = watch::channel(openraft::RaftMetrics::new_initial(1));
        let (_directory, directory_rx) = watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: address,
                reporting_address: address,
            }),
            ..Default::default()
        });

        let (commands, mut received) = mpsc::channel(8);
        let shutdown = CancellationToken::new();
        let reconciler = spawn_placement_reconciler(
            "worker".into(),
            metrics_rx.clone(),
            directory_rx.clone(),
            0,
            None,
            commands.clone(),
            shutdown.clone(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(root.path().to_path_buf()),
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            None,
        );
        let (observed, events) = tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            loop {
                match received.recv().await.unwrap() {
                    AgentCommand::Status { response } => {
                        response.send(vec![]).unwrap();
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                    }
                    AgentCommand::Deploy { events, .. } => {
                        let saved = crate::cluster::applied::load(&checkpoint).unwrap();
                        break (saved, events);
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(
            observed.contains_key(&("interrupted".into(), "rbtest-interrupted".into())),
            "runtime work was queued before durable ownership existed"
        );

        assert_eq!(observed.values().next(), Some(&AssignmentState::Pending));
        reconciler.abort();
        assert!(reconciler.await.unwrap_err().is_cancelled());
        drop(events);
        *assignments.write().await = NodeAssignments::default();
        let restarted = spawn_placement_reconciler(
            "worker".into(),
            metrics_rx.clone(),
            directory_rx.clone(),
            0,
            None,
            commands.clone(),
            shutdown.clone(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(root.path().to_path_buf()),
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            None,
        );
        // Model a lost cleanup reply before allowing confirmed retirement.
        for attempt in 0..2 {
            tokio::time::timeout(RECONCILE_HANG_GUARD, async {
                loop {
                    match received.recv().await.unwrap() {
                        AgentCommand::Status { response } => {
                            response.send(vec![]).unwrap();
                        }
                        AgentCommand::SyncClusterConsumer { response, .. } => {
                            let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                                published: true,
                                receipts: vec![],
                                requires_allocations: false,
                            }));
                        }
                        AgentCommand::Retire {
                            app_name,
                            namespace,
                            response,
                        } => {
                            assert_eq!(app_name, "interrupted");
                            assert_eq!(namespace, "rbtest-interrupted");
                            assert!(
                                crate::cluster::applied::load(&checkpoint)
                                    .unwrap()
                                    .contains_key(&(app_name, namespace))
                            );
                            if attempt == 1 {
                                response.send(Ok(())).unwrap();
                            }
                            break;
                        }
                        AgentCommand::Deploy { .. } => panic!("withdrawn work was redeployed"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
        }
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            while !crate::cluster::applied::load(&checkpoint)
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        shutdown.cancel();
        restarted.await.unwrap();
        while received.try_recv().is_ok() {}

        // Fail persistence after the leader's response but before Deploy.
        *assignments.write().await = initial;
        refuse_next_write.store(true, std::sync::atomic::Ordering::SeqCst);
        let write_shutdown = CancellationToken::new();
        let write_refused = spawn_placement_reconciler(
            "worker".into(),
            metrics_rx.clone(),
            directory_rx.clone(),
            0,
            None,
            commands.clone(),
            write_shutdown.clone(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(root.path().to_path_buf()),
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            None,
        );
        tokio::time::timeout(RECONCILE_HANG_GUARD, async {
            let mut polls = 0;
            while polls < 2 {
                match received.recv().await.unwrap() {
                    AgentCommand::Status { response } => {
                        response.send(vec![]).unwrap();
                    }
                    AgentCommand::SyncClusterConsumer { response, .. } => {
                        polls += 1;
                        let _ = response.send(Ok(crate::bun::agent::ConsumerUpdate {
                            published: true,
                            receipts: vec![],
                            requires_allocations: false,
                        }));
                    }
                    AgentCommand::Deploy { .. } => {
                        panic!("deployment bypassed failed ownership persistence")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        write_shutdown.cancel();
        write_refused.await.unwrap();
        assert!(checkpoint.is_dir());
        while let Ok(command) = received.try_recv() {
            assert!(!matches!(command, AgentCommand::Deploy { .. }));
        }

        // Unreadable ownership must block new runtime work on restart.
        let refused_shutdown = CancellationToken::new();
        let refused = spawn_placement_reconciler(
            "worker".into(),
            metrics_rx,
            directory_rx,
            0,
            None,
            commands,
            refused_shutdown.clone(),
            crate::cluster::ClusterHttp::plaintext(),
            Some(root.path().to_path_buf()),
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
            None,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(2100), received.recv())
                .await
                .is_err()
        );
        assert!(
            !refused.is_finished(),
            "invalid ownership must retry without mutating resources"
        );
        refused_shutdown.cancel();
        refused.await.unwrap();
        server.abort();
    }

    #[test]
    fn restart_inventory_invalidates_convergence_without_forgetting_ownership() {
        let mut spec = spec_from_toml(
            r#"[app.demo]
image = "busybox:latest"
"#,
        );
        spec.replicas = Replicas::Fixed(1);
        let fingerprint = AssignmentState::Applied {
            fingerprint: serde_json::to_string(&spec).unwrap(),
        };
        let mut applied = BTreeMap::from([
            (("live".into(), "default".into()), fingerprint.clone()),
            (("gone".into(), "default".into()), fingerprint.clone()),
            (("stopped".into(), "default".into()), fingerprint),
        ]);
        let statuses = vec![
            crate::bun::agent::InstanceStatus {
                id: "live-0".into(),
                app_name: "live".into(),
                namespace: "default".into(),
                state: "ready".into(),
                restart_count: 0,
                host_port: None,
                exit_code: None,
                pid: Some(42),
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: None,
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            },
            crate::bun::agent::InstanceStatus {
                id: "stopped-0".into(),
                app_name: "stopped".into(),
                namespace: "default".into(),
                state: "stopped".into(),
                restart_count: 0,
                host_port: None,
                exit_code: Some(0),
                pid: None,
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: None,
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            },
        ];
        retain_live_assignments(&mut applied, &statuses);
        assert!(matches!(
            applied[&("live".into(), "default".into())],
            AssignmentState::Applied { .. }
        ));
        assert_eq!(
            applied[&("gone".into(), "default".into())],
            AssignmentState::Pending
        );
        assert_eq!(
            applied[&("stopped".into(), "default".into())],
            AssignmentState::Pending
        );
        retain_live_assignments(&mut applied, &[]);
        assert_eq!(applied.len(), 3);
        assert!(
            applied
                .values()
                .all(|state| *state == AssignmentState::Pending)
        );
    }

    /// #2610: a halt that kept a healthy replacement beside the old
    /// instances leaves one more replica than the entry's share. A restart
    /// that finds it used to turn the entry Pending, and a held assignment
    /// never deploys over Pending, so the leftover was never retired. The
    /// node still runs the version, so the entry keeps it without a share:
    /// the held assignment applies, and no assignment matches it.
    #[test]
    fn a_restart_that_finds_a_halts_leftover_keeps_the_version_for_a_held_assignment() {
        let mut spec = spec_from_toml(
            r#"[app.web]
image = "web:v1"
"#,
        );
        spec.replicas = Replicas::Fixed(2);
        spec.ordinals = Some(vec![0, 1]);
        let key: (String, String) = ("web".into(), "default".into());
        let mut applied = BTreeMap::from([(
            key.clone(),
            AssignmentState::Applied {
                fingerprint: serde_json::to_string(&spec).unwrap(),
            },
        )]);
        let running = |id: &str| crate::bun::agent::InstanceStatus {
            id: id.into(),
            app_name: "web".into(),
            namespace: "default".into(),
            state: "ready".into(),
            restart_count: 0,
            host_port: None,
            exit_code: None,
            pid: Some(42),
            runtime_unknown: false,
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        };
        let statuses = vec![running("web-0"), running("web-1"), running("web-g2-0")];

        retain_live_assignments(&mut applied, &statuses);

        let entry = &applied[&key];
        assert_ne!(*entry, AssignmentState::Pending);
        assert!(held_assignment_applies(Some(entry), &spec, false));
        assert_ne!(
            *entry,
            AssignmentState::Applied {
                fingerprint: serde_json::to_string(&spec).unwrap(),
            },
            "the assignment must deploy again to retire the leftover"
        );
    }

    // -- M14: reconciler deploy-wait timeout ---------------------------------

    #[tokio::test]
    async fn deploy_outcome_is_ok_on_complete() {
        let (tx, rx) = mpsc::channel(4);
        tx.send(ApplyEvent::Complete {
            created: 1,
            instances: vec!["web-0".to_string()],
        })
        .await
        .unwrap();
        assert!(deploy_outcome(rx, Duration::from_secs(5)).await.is_ok());
    }

    #[tokio::test]
    async fn deploy_outcome_carries_the_agents_error_message() {
        let (tx, rx) = mpsc::channel(4);
        let message = "init container 0 failed for instance default__web-0: \
                       exited with code 1: runc run failed: container's cgroup is not empty";
        tx.send(ApplyEvent::Error {
            status: None,
            message: message.to_string(),
        })
        .await
        .unwrap();
        // The agent closes the stream once the deploy has finished; the
        // reader waits for that, since a rollout reports its abort last.
        drop(tx);
        let error = deploy_outcome(rx, Duration::from_secs(5))
            .await
            .expect_err("an Error event must fail the deploy");
        assert!(
            matches!(&error, DeployWaitError::Failed(reason) if reason == message),
            "the agent's reason was dropped: {error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("container's cgroup is not empty")
        );
    }

    /// #1967: a node's refusal for lack of room is told apart from other
    /// failures, and a yielding one from a full one, so the reconciler
    /// retries each at its own pace.
    #[tokio::test]
    async fn deploy_outcome_tells_capacity_refusals_apart() {
        use crate::bun::execution_budget::CapacityRefusalKind;
        for (status, kind) in [
            (
                crate::bun::CAPACITY_YIELDING_STATUS,
                CapacityRefusalKind::Yielding,
            ),
            (crate::bun::CAPACITY_FULL_STATUS, CapacityRefusalKind::Full),
        ] {
            let (tx, rx) = mpsc::channel(4);
            let message =
                "node capacity cannot admit cpu=100m mem=32Mi; available cpu=900m mem=14Mi";
            tx.send(ApplyEvent::Error {
                status: Some(status),
                message: message.to_string(),
            })
            .await
            .unwrap();
            drop(tx);
            let error = deploy_outcome(rx, Duration::from_secs(5))
                .await
                .expect_err("a refusal must fail the deploy");
            assert!(
                matches!(&error, DeployWaitError::CapacityRefused { kind: got, message: reason }
                    if *got == kind && reason == message),
                "{error:?}"
            );
            assert_eq!(error.to_string(), message);
        }
    }

    /// #692: a rollout's abort follows the error that caused it, and it's
    /// what the reconciler reports to the leader.
    #[tokio::test]
    async fn deploy_outcome_reports_a_rollout_abort_that_follows_the_error() {
        let (tx, rx) = mpsc::channel(4);
        for event in [
            ApplyEvent::Error {
                status: None,
                message: "default__web-g1-0 failed its health check".into(),
            },
            ApplyEvent::RolloutAborted {
                app: "web".into(),
                rolled_back: true,
                reason: "rolled back — old instances preserved".into(),
            },
            ApplyEvent::Error {
                status: None,
                message: "rolled back — old instances preserved".into(),
            },
        ] {
            tx.send(event).await.unwrap();
        }
        drop(tx);
        assert!(matches!(
            deploy_outcome(rx, Duration::from_secs(5)).await,
            Err(DeployWaitError::RolloutAborted { rolled_back: true, ref reason, .. })
                if reason.ends_with("rolled back — old instances preserved")
        ));
    }

    /// #1111: the abort alone says only that the node rolled back. The
    /// error before it says why, and the leader's `RolloutFailed` mark and
    /// `relish wtf` need that too.
    #[tokio::test]
    async fn a_rollout_abort_reason_keeps_the_first_error() {
        let (tx, rx) = mpsc::channel(8);
        for event in [
            ApplyEvent::Error {
                status: None,
                message: "node capacity cannot admit cpu=100m mem=32Mi".into(),
            },
            ApplyEvent::Error {
                status: None,
                message: "a later error".into(),
            },
            ApplyEvent::RolloutAborted {
                app: "web".into(),
                rolled_back: true,
                reason: "rolled back — old instances preserved".into(),
            },
            ApplyEvent::Error {
                status: None,
                message: "rolled back — old instances preserved".into(),
            },
        ] {
            tx.send(event).await.unwrap();
        }
        drop(tx);
        let Err(DeployWaitError::RolloutAborted { reason, .. }) =
            deploy_outcome(rx, Duration::from_secs(5)).await
        else {
            panic!("the abort must be the outcome");
        };
        assert_eq!(
            reason,
            "node capacity cannot admit cpu=100m mem=32Mi; rolled back — old instances preserved"
        );
    }

    /// An abort with no error before it keeps its own reason.
    #[tokio::test]
    async fn a_rollout_abort_without_an_earlier_error_keeps_its_reason() {
        let (tx, rx) = mpsc::channel(4);
        tx.send(ApplyEvent::RolloutAborted {
            app: "web".into(),
            rolled_back: true,
            reason: "rolled back — old instances preserved".into(),
        })
        .await
        .unwrap();
        drop(tx);
        assert!(matches!(
            deploy_outcome(rx, Duration::from_secs(5)).await,
            Err(DeployWaitError::RolloutAborted { ref reason, .. })
                if reason == "rolled back — old instances preserved"
        ));
    }

    /// The events a node sends when a roll of `web` can't reserve room for
    /// its first replacement: the capacity refusal, then the abort.
    async fn capacity_refused_roll() -> Result<(), DeployWaitError> {
        let (tx, rx) = mpsc::channel(4);
        for event in [
            ApplyEvent::Error {
                status: Some(crate::bun::CAPACITY_FULL_STATUS),
                message: "node capacity cannot admit cpu=1000m mem=16Mi; \
                          available cpu=500m mem=1314Mi"
                    .into(),
            },
            ApplyEvent::RolloutAborted {
                app: "web".into(),
                rolled_back: true,
                reason: "rolled back — old instances preserved".into(),
            },
            ApplyEvent::Error {
                status: None,
                message: "rolled back — old instances preserved".into(),
            },
        ] {
            tx.send(event).await.unwrap();
        }
        drop(tx);
        deploy_outcome(rx, Duration::from_secs(5)).await
    }

    fn web_spec(image: &str, replicas: u32) -> AppSpec {
        toml::from_str(&format!("image = \"{image}\"\nreplicas = {replicas}\n")).unwrap()
    }

    fn applied_at(spec: &AppSpec) -> AssignmentState {
        AssignmentState::Applied {
            fingerprint: serde_json::to_string(spec).unwrap(),
        }
    }

    /// #2609: a scale-up whose share this node couldn't fit redeployed the
    /// version it already ran. Its abort isn't a failed rollout: nothing
    /// new was rolled out, so nothing rolled back. The outcome is the
    /// node's capacity refusal, which moves the replica elsewhere, and the
    /// leader isn't told the spec failed (it used to read "RolloutFailed …
    /// rolled back — old instances preserved" while 9 of 12 ran).
    #[tokio::test]
    async fn an_aborted_redeploy_of_the_version_the_node_ran_is_its_capacity_refusal() {
        let before = applied_at(&web_spec("nginx:1", 3));
        let version = crate::meat::deploy_types::rollout_fingerprint(&web_spec("nginx:1", 4));

        let outcome =
            rollout_of_a_new_version(capacity_refused_roll().await, Some(&before), &version);

        let Err(DeployWaitError::CapacityRefused { kind, message }) = outcome else {
            panic!("the capacity refusal must be the outcome: {outcome:?}");
        };
        assert_eq!(
            kind,
            crate::bun::execution_budget::CapacityRefusalKind::Full
        );
        assert_eq!(
            message,
            "node capacity cannot admit cpu=1000m mem=16Mi; available cpu=500m mem=1314Mi"
        );
    }

    /// The events of a roll of `web` whose replacement failed for a reason
    /// other than room (`first`, when the node sent one), then the abort.
    async fn roll_aborted_after(first: Option<&str>) -> Result<(), DeployWaitError> {
        let (tx, rx) = mpsc::channel(4);
        if let Some(message) = first {
            tx.send(ApplyEvent::Error {
                status: None,
                message: message.into(),
            })
            .await
            .unwrap();
        }
        tx.send(ApplyEvent::RolloutAborted {
            app: "web".into(),
            rolled_back: true,
            reason: "rolled back — old instances preserved".into(),
        })
        .await
        .unwrap();
        drop(tx);
        deploy_outcome(rx, Duration::from_secs(5)).await
    }

    /// #2609 review: only a capacity refusal makes a roll of the converged
    /// version no rollout. A converged version that starts crash-looping
    /// can't be taken in place either, and its roll's failed health check
    /// is a real rollout failure: swallowing it would let the leader keep
    /// handing the broken version to empty nodes. An abort with no cause
    /// says nothing about room, so it stays a failure too.
    #[tokio::test]
    async fn an_aborted_redeploy_of_the_converged_version_for_another_cause_is_still_reported() {
        let before = applied_at(&web_spec("nginx:1", 3));
        let version = crate::meat::deploy_types::rollout_fingerprint(&web_spec("nginx:1", 4));
        for first in [Some("default__web-g2-0 failed its health check"), None] {
            let outcome =
                rollout_of_a_new_version(roll_aborted_after(first).await, Some(&before), &version);
            assert!(
                matches!(&outcome, Err(DeployWaitError::RolloutAborted { reason, .. })
                    if reason.ends_with("rolled back — old instances preserved")),
                "{first:?}: {outcome:?}"
            );
        }
    }

    /// #2609: a new version's abort is still a failed rollout, with the
    /// reason the leader marks it by.
    #[tokio::test]
    async fn an_aborted_rollout_of_a_new_version_stays_a_rollout_failure() {
        let version = crate::meat::deploy_types::rollout_fingerprint(&web_spec("nginx:2", 3));
        for before in [
            Some(applied_at(&web_spec("nginx:1", 3))),
            Some(AssignmentState::Pending),
            None,
        ] {
            let outcome =
                rollout_of_a_new_version(capacity_refused_roll().await, before.as_ref(), &version);
            assert!(
                matches!(&outcome, Err(DeployWaitError::RolloutAborted { reason, .. })
                    if reason.ends_with("rolled back — old instances preserved")),
                "{before:?}: {outcome:?}"
            );
        }
    }

    /// The reconciler waits long enough for a large share to roll and, if
    /// it aborts, to roll back.
    #[test]
    fn deploy_terminal_timeout_grows_with_the_share() {
        let spec = |replicas: u32| -> AppSpec {
            toml::from_str(&format!(
                "image = \"web:v1\"\nreplicas = {replicas}\n[deploy]\n\
                 health_timeout = \"60s\"\ndrain_timeout = \"30s\"\n"
            ))
            .unwrap()
        };
        // Health 60 s, drain 30 s and a claim's 60 s patience, twice over.
        assert_eq!(
            deploy_terminal_timeout(&spec(1)),
            DEPLOY_TERMINAL_TIMEOUT + Duration::from_secs(300)
        );
        assert_eq!(
            deploy_terminal_timeout(&spec(10)),
            DEPLOY_TERMINAL_TIMEOUT + Duration::from_secs(3000)
        );
    }

    /// #1121: retiring an old replica also waits out its pre-stop bound and
    /// its own stop grace, so the deadline grows by both.
    #[test]
    fn deploy_terminal_timeout_counts_the_stop_hooks() {
        let spec: AppSpec = toml::from_str(
            "image = \"web:v1\"\nstop_grace = \"45s\"\npre_stop = [\"drain\"]\n\
             pre_stop_timeout = \"15s\"\n[deploy]\nhealth_timeout = \"60s\"\n\
             drain_timeout = \"30s\"\n",
        )
        .unwrap();
        assert_eq!(
            deploy_terminal_timeout(&spec),
            DEPLOY_TERMINAL_TIMEOUT + Duration::from_secs(2 * (60 + 30 + 45 + 15 + 60))
        );
    }

    /// A held assignment (#692) only starts a first placement, or follows a
    /// scale change of the version this node already runs.
    #[test]
    fn a_held_assignment_never_replaces_another_version() {
        let spec = |image: &str, replicas: u32| -> AppSpec {
            toml::from_str(&format!("image = {image:?}\nreplicas = {replicas}\n")).unwrap()
        };
        let applied = |spec: &AppSpec| AssignmentState::Applied {
            fingerprint: serde_json::to_string(spec).unwrap(),
        };
        let held = spec("web:v1", 2);
        assert!(held_assignment_applies(None, &held, false));
        assert!(held_assignment_applies(
            Some(&applied(&spec("web:v1", 1))),
            &held,
            false
        ));
        assert!(!held_assignment_applies(
            Some(&applied(&spec("web:v2", 2))),
            &held,
            false
        ));
        assert!(!held_assignment_applies(
            Some(&AssignmentState::Pending),
            &held,
            false
        ));
        // A lost share never lets a held deploy replace a version that runs.
        assert!(!held_assignment_applies(
            Some(&applied(&spec("web:v2", 2))),
            &held,
            true
        ));
    }

    /// #2700: a pending entry with nothing running is a share the node lost,
    /// and a held assignment starts it again like a first placement.
    #[test]
    fn a_held_assignment_restarts_a_lost_share() {
        let held: AppSpec = toml::from_str("image = \"web:v1\"\nreplicas = 2\n").unwrap();
        assert!(held_assignment_applies(
            Some(&AssignmentState::Pending),
            &held,
            true
        ));
    }

    #[tokio::test]
    async fn deploy_outcome_reports_a_closed_stream() {
        let (tx, rx) = mpsc::channel::<ApplyEvent>(4);
        drop(tx);
        assert!(matches!(
            deploy_outcome(rx, Duration::from_secs(5)).await,
            Err(DeployWaitError::Closed)
        ));
    }

    #[tokio::test]
    async fn deploy_outcome_times_out_on_a_hung_deploy() {
        // The sender is held open and never emits a terminal event — modelling
        // a stuck image pull / hung runtime. Without the timeout this would
        // wedge the reconcile tick forever; with it, the deploy is treated as
        // not-applied so the tick returns and retries.
        let (tx, rx) = mpsc::channel::<ApplyEvent>(4);
        let started = Instant::now();
        let result = deploy_outcome(rx, Duration::from_millis(100)).await;
        assert!(
            matches!(result, Err(DeployWaitError::TimedOut(_))),
            "a hung deploy must time out, not block: {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "it must not block"
        );
        drop(tx);
    }

    fn member(name: &str, port: u16) -> MembershipSnapshot {
        MembershipSnapshot {
            node_id: NodeId::new(name),
            address: format!("127.0.0.1:{port}").parse().unwrap(),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: BTreeMap::new().into(),
            first_seen: Instant::now(),
            resources: None,
        }
    }

    fn report(cpu_total: u32, cpu_used: u32) -> StateReport {
        StateReport {
            has_buildah: false,
            node_id: NodeId::new("x"),
            timestamp: SystemTime::now(),
            running_apps: vec![],
            cached_specs: vec![],
            rollouts: Vec::new(),
            resource_usage: ResourceUsage {
                cpu_used_millicores: cpu_used,
                memory_used_mb: 256,
                disk_used_mb: 0,
                gpu_used: 0,
                gpu_total: 0,
                allocated_ports: vec![],
                cpu_total_millicores: cpu_total,
                memory_total_mb: 8192,
            },
            event_log: vec![],
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
        }
    }

    fn readiness(name: &str, ready: bool) -> crate::reporting::types::NodeReadinessReport {
        crate::reporting::types::NodeReadinessReport {
            node_id: NodeId::new(name),
            evidence: crate::bun::readiness::NodeReadinessEvidence {
                ready,
                observed_at_unix_ms: 1,
                subsystems: vec![crate::bun::readiness::SubsystemEvidence {
                    name: "agent".to_string(),
                    critical: true,
                    state: if ready {
                        crate::bun::readiness::SubsystemState::Ready
                    } else {
                        crate::bun::readiness::SubsystemState::Degraded
                    },
                    state_since_unix_ms: 1,
                    last_error: None,
                    last_error_unix_ms: None,
                    restart_count: 0,
                }],
            },
        }
    }

    /// #631: the assessment is unknown while any member's evidence is
    /// missing or stale, and the reason names each one: a suspect node, an
    /// alive one with no fresh report, and one not heard from yet.
    #[test]
    fn an_assessment_names_every_member_it_has_no_fresh_evidence_from() {
        let mut suspect = member("n3", 9003);
        suspect.state = NodeState::Suspect;
        let members = vec![
            member("n1", 9001),
            member("n2", 9002),
            suspect,
            member("n4", 9004),
        ];
        let mut cache = ClusterStateCache::new();
        for name in ["n1", "n4"] {
            cache.set_node(sched_node(name, 1000, BTreeMap::new()));
        }
        let pass = PassMembers {
            unheard: HashSet::from([NodeId::new("n4")]),
            ..PassMembers::default()
        };
        assert_eq!(
            stale_for_assessment(&members, &pass, &cache),
            [
                "n2 has no fresh report",
                "n3 is suspect",
                "n4 hasn't said it's ready yet"
            ]
        );
        assert!(stale_for_assessment(&members[..1], &pass, &cache).is_empty());
    }

    #[test]
    fn cache_includes_only_alive_nodes_with_reported_capacity() {
        let mut dead = member("dead", 2);
        dead.state = NodeState::Dead;
        let members = vec![member("a", 1), dead, member("unreported", 3)];

        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::new(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        reports.reports.insert(NodeId::new("a"), report(4000, 250));
        // "dead" has a report but isn't alive; "unreported" is alive
        // but has no report — both are excluded.
        reports.reports.insert(NodeId::new("dead"), report(4000, 0));

        reports.receive_deadlines = reports
            .reports
            .keys()
            .map(|node| {
                (
                    node.clone(),
                    tokio::time::Instant::now() + Duration::from_secs(30),
                )
            })
            .collect();
        let cache = build_cluster_cache(&members, &reports);
        assert_eq!(cache.node_count(), 1);
        let node = cache.get_node(&NodeId::new("a")).unwrap();
        assert_eq!(node.allocatable.cpu_millicores, 4000);
        assert_eq!(node.allocated.cpu_millicores, 250);
        assert!(!node.ready, "missing readiness evidence must fail closed");

        reports
            .readiness
            .insert(NodeId::new("a"), readiness("a", true));
        assert!(
            build_cluster_cache(&members, &reports)
                .get_node(&NodeId::new("a"))
                .unwrap()
                .ready
        );
    }

    #[test]
    fn cache_carries_the_gpus_a_node_reports() {
        let members = vec![member("gpu", 1)];
        let mut gpu = report(4000, 0);
        gpu.resource_usage.gpu_total = 4;
        gpu.resource_usage.gpu_used = 1;
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::from([(NodeId::new("gpu"), gpu)]),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        reports.receive_deadlines = HashMap::from([(
            NodeId::new("gpu"),
            tokio::time::Instant::now() + Duration::from_secs(30),
        )]);
        let cache = build_cluster_cache(&members, &reports);
        let node = cache.get_node(&NodeId::new("gpu")).unwrap();
        assert_eq!(node.allocatable.gpus, 4);
        assert_eq!(node.allocated.gpus, 1);
    }

    #[test]
    fn cache_preserves_live_egress_capability() {
        let members = vec![member("guarded", 1)];
        let guarded = report(4000, 0);
        let capability = crate::reporting::types::NodeCapabilityReport {
            node_id: NodeId::new("guarded"),
            capabilities: crate::meat::cluster_state::NodeCapabilities {
                egress: crate::sesame::egress::EgressEnforcementCapability {
                    connect_ipv4: true,
                    connect_ipv6: true,
                    udp_ipv4: true,
                    udp_ipv6: true,
                    pre_start: true,
                },
                dns: Default::default(),
                process: Default::default(),
                containers: true,
                secret_providers: Default::default(),
                runtime_knobs: Default::default(),
                shared_network: false,
                volume_snapshots: false,
                writer_lease: false,
            },
            egress_enforcement: Vec::new(),
            egress_degraded: false,
            egress_affected_workloads: Vec::new(),
        };
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::from([(NodeId::new("guarded"), guarded)]),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::from([(NodeId::new("guarded"), capability)]),
            readiness: HashMap::new(),
        };

        reports.receive_deadlines = reports
            .reports
            .keys()
            .map(|node| {
                (
                    node.clone(),
                    tokio::time::Instant::now() + Duration::from_secs(30),
                )
            })
            .collect();
        let cache = build_cluster_cache(&members, &reports);

        assert!(
            cache
                .get_node(&NodeId::new("guarded"))
                .unwrap()
                .capabilities
                .egress
                .can_enforce_allowlist()
        );
    }

    #[test]
    fn unenforced_running_workload_degrades_node_readiness() {
        let members = vec![member("unsafe", 1)];
        let mut unsafe_report = report(4000, 0);
        unsafe_report
            .running_apps
            .push(running_app("prod", "payer", 8080, true));
        let capability = crate::reporting::types::NodeCapabilityReport {
            node_id: NodeId::new("unsafe"),
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            egress_enforcement: vec![crate::reporting::types::EgressEnforcementEvidence {
                app_name: "payer".to_string(),
                namespace: "prod".to_string(),
                instance_id: 0,
                status: crate::reporting::types::EgressEnforcementStatus::Unenforced,
            }],
            egress_degraded: true,
            egress_affected_workloads: vec![crate::reporting::types::EgressAffectedWorkload {
                app_name: "payer".to_string(),
                namespace: "prod".to_string(),
            }],
        };
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::from([(NodeId::new("unsafe"), unsafe_report)]),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::from([(NodeId::new("unsafe"), capability)]),
            readiness: HashMap::new(),
        };

        reports.receive_deadlines = reports
            .reports
            .keys()
            .map(|node| {
                (
                    node.clone(),
                    tokio::time::Instant::now() + Duration::from_secs(30),
                )
            })
            .collect();
        let cache = build_cluster_cache(&members, &reports);

        assert!(!cache.get_node(&NodeId::new("unsafe")).unwrap().ready);
    }

    #[test]
    fn cache_skips_zero_capacity_reports() {
        let members = vec![member("zero", 1)];
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::new(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        reports.reports.insert(NodeId::new("zero"), report(0, 0));

        reports.receive_deadlines = reports
            .reports
            .keys()
            .map(|node| {
                (
                    node.clone(),
                    tokio::time::Instant::now() + Duration::from_secs(30),
                )
            })
            .collect();
        let cache = build_cluster_cache(&members, &reports);
        assert_eq!(cache.node_count(), 0);
    }

    fn spec_from_toml(body: &str) -> AppSpec {
        let config = crate::config::Config::parse(body).unwrap();
        config.app.into_values().next().unwrap()
    }

    fn running_app(
        namespace: &str,
        name: &str,
        host_port: u16,
        healthy: bool,
    ) -> crate::reporting::types::RunningApp {
        use crate::reporting::types::{AppResourceUsage, ReportHealthStatus, RunningApp};
        RunningApp {
            execution: None,
            app_name: name.to_string(),
            namespace: namespace.to_string(),
            instance_id: 0,
            image: "x:1".to_string(),
            port: Some(host_port),
            health_status: if healthy {
                ReportHealthStatus::Healthy
            } else {
                ReportHealthStatus::Starting
            },
            uptime: Duration::from_secs(1),
            resource_usage: AppResourceUsage::default(),
        }
    }

    #[test]
    fn retired_vips_are_reserved_for_departing_and_previously_withdrawn_services() {
        use crate::onion::{catalog::EndpointCatalog, service_id::ServiceId, vip::VirtualIP};
        let mut original =
            EndpointCatalog::rebuild([(ServiceId::new("default", "old"), 80, vec![])]).unwrap();
        let reserved = VirtualIP::from_service_id(&ServiceId::new("default", "new"));
        original.services.get_mut("default__old").unwrap().vip = reserved;
        for already_withdrawn in [false, true] {
            let mut desired = crate::council::types::DesiredState::default();
            desired.endpoint_consumers.insert("reader".into());
            desired.endpoint_withdrawals = desired
                .endpoint_withdrawals
                .plan_publication(
                    &EndpointCatalog::default(),
                    &original,
                    &desired.endpoint_consumers,
                )
                .unwrap();
            if already_withdrawn {
                desired.endpoint_withdrawals = desired
                    .endpoint_withdrawals
                    .plan_publication(
                        &original,
                        &EndpointCatalog::default(),
                        &desired.endpoint_consumers,
                    )
                    .unwrap();
            } else {
                desired.endpoint_catalog = original.clone().into();
            }
            desired.apps.insert(
                crate::meat::types::AppId::new("new", "default"),
                spec_from_toml("[app.new]\nimage = \"x:1\"\nport = 80\n"),
            );
            let candidate =
                build_endpoint_catalog(&[], &AggregatedState::default(), &desired).unwrap();
            assert_ne!(candidate.services["default__new"].vip, reserved);
            assert!(
                desired
                    .endpoint_withdrawals
                    .plan_publication(
                        &desired.endpoint_catalog,
                        &candidate,
                        &desired.endpoint_consumers
                    )
                    .is_ok()
            );
        }
    }

    #[test]
    fn producer_scheduler_filters_retired_and_uncorrelated_reports_but_preserves_successors() {
        let mut desired = crate::council::types::DesiredState::default();
        desired.apps.insert(
            crate::meat::types::AppId::new("web", "default"),
            spec_from_toml("[app.web]\nimage = \"x:1\"\nport = 80\n"),
        );
        let execution: crate::grill::RuntimeExecution = serde_json::from_value(serde_json::json!({
            "instance_id": "default__web-0", "generation": "a".repeat(64)
        }))
        .unwrap();
        desired.producer_retirements = desired
            .producer_retirements
            .plan_retirement("a", &execution)
            .unwrap()
            .into();
        let mut successor = execution.clone();
        successor.generation = "b".repeat(64).try_into().unwrap();
        for original in [None, Some(execution), Some(successor.clone())] {
            let mut report = report(4000, 0);
            let mut app = running_app("default", "web", 30001, true);
            app.execution = original.clone();
            report.running_apps = vec![app];
            let mut reports = AggregatedState::default();
            reports.reports.insert(NodeId::new("a"), report);
            let catalog = build_endpoint_catalog(&[member("a", 1)], &reports, &desired).unwrap();
            assert_eq!(
                catalog.services["default__web"].backends.len(),
                usize::from(original == Some(successor.clone()))
            );
        }
    }

    /// #2438: a backend's health flipping publishes that service, not the
    /// whole catalogue: the Raft entry stays small however many services
    /// the cluster runs.
    #[test]
    fn one_backends_health_flip_is_published_as_a_small_entry() {
        use crate::onion::catalog::{CatalogBackend, EndpointCatalog};
        use crate::onion::service_id::ServiceId;
        let services = |flipped: bool| {
            (0..200).map(move |service| {
                let backends = (0..10)
                    .map(|backend| CatalogBackend {
                        execution: None,
                        node_id: format!("node-{backend}"),
                        node_ip: std::net::Ipv4Addr::new(10, 0, 0, backend + 1),
                        host_port: 30000 + u16::from(backend),
                        healthy: !(flipped && service == 7 && backend == 3),
                    })
                    .collect();
                (
                    ServiceId::new("default", format!("svc-{service}")),
                    8080,
                    backends,
                )
            })
        };
        let desired = crate::council::types::DesiredState {
            endpoint_catalog: EndpointCatalog::rebuild(services(false)).unwrap().into(),
            ..Default::default()
        };
        let next = desired.endpoint_catalog.reconcile(services(true)).unwrap();
        let publication = endpoint_publication(&desired, next).expect("a change publishes");
        let size = serde_json::to_vec(&publication).unwrap().len();
        assert!(size < 4096, "a one-backend change took {size} bytes");
        assert_eq!(
            endpoint_publication(&desired, EndpointCatalog::clone(&desired.endpoint_catalog)),
            None
        );
    }

    #[test]
    fn build_endpoint_catalog_aggregates_backends_across_nodes() {
        use crate::onion::service_id::ServiceId;

        // Two nodes each run one instance of the same service (`default/api`);
        // the catalogue must carry both backends with each node's real IP.
        let members = vec![member("node-a", 5001), member("node-b", 5002)];
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::new(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        let mut ra = report(4000, 100);
        ra.running_apps = vec![running_app("default", "api", 30001, true)];
        let execution = crate::grill::RuntimeExecution {
            instance_id: crate::grill::InstanceId("default__api-g3-0".into()),
            generation: crate::grill::RuntimeGeneration::process("private-runtime-generation"),
        };
        ra.running_apps[0].execution = Some(execution.clone());
        reports.reports.insert(NodeId::new("node-a"), ra);
        let mut rb = report(4000, 100);
        rb.running_apps = vec![running_app("default", "api", 30002, false)];
        reports.reports.insert(NodeId::new("node-b"), rb);

        // Declared container port comes from the desired spec.
        let mut desired = crate::council::types::DesiredState::default();
        desired.apps.insert(
            crate::meat::types::AppId::new("api", "default"),
            spec_from_toml("[app.api]\nimage = \"x:1\"\nport = 3000\n"),
        );

        let catalog = build_endpoint_catalog(&members, &reports, &desired).unwrap();
        let svc = catalog.resolve(&ServiceId::new("default", "api")).unwrap();
        assert_eq!(svc.port, 3000, "declared port taken from the spec");
        assert_eq!(svc.backends.len(), 2, "both nodes' backends present");
        assert_eq!(
            svc.backends
                .iter()
                .find(|backend| backend.node_id == "node-a")
                .unwrap()
                .execution,
            Some(execution)
        );
        assert!(
            svc.backends
                .iter()
                .any(|b| b.node_id == "node-a" && b.healthy)
        );
        assert!(
            svc.backends
                .iter()
                .any(|b| b.node_id == "node-b" && !b.healthy)
        );
    }

    /// The leader compares the catalogue it builds with the committed one
    /// every tick, and publishes when they differ. Reports arrive in a
    /// `HashMap`, so the nodes come out in a different order on every
    /// build; an idle cluster's unchanged catalogue then compared unequal,
    /// was republished about 16 times a minute, and every node rewrote and
    /// fsynced `discovery.json` for each (#2636). However the reports are
    /// ordered, the same backends build the same catalogue.
    #[test]
    fn an_unchanged_catalogue_is_not_republished_whatever_order_the_reports_arrive_in() {
        let nodes: Vec<String> = (0..16).map(|index| format!("node-{index:02}")).collect();
        let members: Vec<MembershipSnapshot> = nodes
            .iter()
            .enumerate()
            .map(|(index, name)| member(name, 5000 + index as u16))
            .collect();
        let mut desired = crate::council::types::DesiredState::default();
        desired.apps.insert(
            crate::meat::types::AppId::new("api", "default"),
            spec_from_toml("[app.api]\nimage = \"x:1\"\nport = 3000\n"),
        );
        // Each build gets a fresh `HashMap`, as each tick's aggregated
        // reports do, and each node lists its two instances in turn order.
        let reports_in = |reversed: bool| {
            let mut reports = AggregatedState::default();
            for (index, name) in nodes.iter().enumerate() {
                let mut node_report = report(4000, 100);
                let port = 30000 + 2 * index as u16;
                node_report.running_apps = vec![
                    running_app("default", "api", port, true),
                    running_app("default", "api", port + 1, true),
                ];
                if reversed {
                    node_report.running_apps.reverse();
                }
                reports.reports.insert(NodeId::new(name), node_report);
            }
            reports
        };

        let first = build_endpoint_catalog(&members, &reports_in(false), &desired).unwrap();
        desired.endpoint_catalog = first.clone().into();
        for build in 0..20 {
            let next =
                build_endpoint_catalog(&members, &reports_in(build % 2 == 1), &desired).unwrap();
            assert_eq!(
                next, first,
                "build {build} reordered an unchanged catalogue"
            );
            assert_eq!(
                endpoint_publication(&desired, next),
                None,
                "build {build} republished an unchanged catalogue"
            );
        }
    }

    /// Every node enforces a target's `allow_from` for its own callers, so
    /// the catalogue carries it from the spec, and a changed list changes
    /// the catalogue (#2216). An empty list asks for nothing, like none.
    #[test]
    fn build_endpoint_catalog_carries_each_services_allow_from() {
        use crate::onion::service_id::ServiceId;

        let members = vec![member("node-a", 5001)];
        let reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::new(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        let mut desired = crate::council::types::DesiredState::default();
        desired.apps.insert(
            crate::meat::types::AppId::new("db", "backend"),
            spec_from_toml(
                "[app.db]\nimage = \"x:1\"\nport = 5432\n\
                 [app.db.firewall]\nallow_from = [\"shop/api\"]\n",
            ),
        );
        desired.apps.insert(
            crate::meat::types::AppId::new("web", "shop"),
            spec_from_toml(
                "[app.web]\nimage = \"x:1\"\nport = 80\n[app.web.firewall]\nallow_from = []\n",
            ),
        );

        let catalog = build_endpoint_catalog(&members, &reports, &desired).unwrap();
        let db = catalog.resolve(&ServiceId::new("backend", "db")).unwrap();
        assert_eq!(db.allow_from, Some(vec!["shop/api".to_string()]));
        let web = catalog.resolve(&ServiceId::new("shop", "web")).unwrap();
        assert_eq!(web.allow_from, None);

        // Widening the list changes the committed catalogue, so every node
        // is sent the new one.
        desired.endpoint_catalog = catalog.clone().into();
        desired.apps.insert(
            crate::meat::types::AppId::new("db", "backend"),
            spec_from_toml(
                "[app.db]\nimage = \"x:1\"\nport = 5432\n\
                 [app.db.firewall]\nallow_from = [\"shop/api\", \"shop/web\"]\n",
            ),
        );
        let widened = build_endpoint_catalog(&members, &reports, &desired).unwrap();
        assert_ne!(widened, catalog);
        assert_eq!(
            widened
                .resolve(&ServiceId::new("backend", "db"))
                .unwrap()
                .allow_from,
            Some(vec!["shop/api".to_string(), "shop/web".to_string()])
        );
    }

    /// A live node that hasn't reported under this leader keeps the backends
    /// the committed catalogue gave it. A fresh leader starts with no reports
    /// at all, and a restarted agent needs a few seconds before its first one;
    /// dropping those backends made every node's connect hook refuse live
    /// services with EPERM until the reports arrived (V02 soak).
    #[test]
    fn build_endpoint_catalog_keeps_committed_backends_of_live_unreported_nodes() {
        use crate::onion::catalog::CatalogBackend;

        let mut desired = crate::council::types::DesiredState::default();
        desired.apps.insert(
            crate::meat::types::AppId::new("redis", "default"),
            spec_from_toml("[app.redis]\nimage = \"x:1\"\nport = 6379\n"),
        );
        let execution: crate::grill::RuntimeExecution = serde_json::from_value(serde_json::json!({
            "instance_id": "default__redis-0", "generation": "a".repeat(64)
        }))
        .unwrap();
        let committed = CatalogBackend {
            execution: Some(execution.clone()),
            node_id: "node-b".into(),
            node_ip: "127.0.0.1".parse().unwrap(),
            host_port: 36555,
            healthy: true,
        };
        desired.endpoint_catalog =
            build_endpoint_catalog(&[], &AggregatedState::default(), &desired)
                .unwrap()
                .into();
        desired
            .endpoint_catalog
            .services
            .get_mut("default__redis")
            .unwrap()
            .backends = vec![committed.clone()];

        // Only the new leader has reported so far.
        let mut reports = AggregatedState::default();
        reports
            .reports
            .insert(NodeId::new("node-a"), report(4000, 0));
        let members = vec![member("node-a", 5001), member("node-b", 5002)];
        let catalog = build_endpoint_catalog(&members, &reports, &desired).unwrap();
        assert_eq!(
            catalog.services["default__redis"].backends,
            vec![committed.clone()],
            "a live node's committed backend survives until it reports"
        );

        // Suspect is still a member that may be serving.
        let mut suspect = members.clone();
        suspect[1].state = NodeState::Suspect;
        let catalog = build_endpoint_catalog(&suspect, &reports, &desired).unwrap();
        assert_eq!(catalog.services["default__redis"].backends.len(), 1);

        // Its own report is authoritative, even when it names nothing.
        let mut reported = reports.clone();
        reported
            .reports
            .insert(NodeId::new("node-b"), report(4000, 0));
        let catalog = build_endpoint_catalog(&members, &reported, &desired).unwrap();
        assert!(catalog.services["default__redis"].backends.is_empty());

        // A dead, departed or re-addressed node can't be serving there.
        for gone in [Some(NodeState::Dead), Some(NodeState::Left), None] {
            let mut members = members.clone();
            match gone {
                Some(state) => members[1].state = state,
                None => {
                    members.pop();
                }
            }
            let catalog = build_endpoint_catalog(&members, &reports, &desired).unwrap();
            assert!(
                catalog.services["default__redis"].backends.is_empty(),
                "{gone:?}"
            );
        }
        let mut moved = members.clone();
        moved[1].address = "127.0.0.2:5002".parse().unwrap();
        let catalog = build_endpoint_catalog(&moved, &reports, &desired).unwrap();
        assert!(catalog.services["default__redis"].backends.is_empty());

        // A producer retirement still withdraws it.
        let mut retiring = desired.clone();
        retiring.producer_retirements = retiring
            .producer_retirements
            .plan_retirement("node-b", &execution)
            .unwrap()
            .into();
        let catalog = build_endpoint_catalog(&members, &reports, &retiring).unwrap();
        assert!(catalog.services["default__redis"].backends.is_empty());

        // A deleted app takes its service with it.
        let mut deleted = desired.clone();
        deleted.apps.clear();
        let catalog = build_endpoint_catalog(&members, &reports, &deleted).unwrap();
        assert!(
            catalog
                .services
                .get("default__redis")
                .is_none_or(|service| service.backends.is_empty())
        );
    }

    /// A report that names no execution is taken as it stands: the leader
    /// doesn't lend it the committed backend's. A restart keeps the node,
    /// address, port and replica, so a lent execution would be the
    /// predecessor's. Fencing the running generation then left that
    /// backend in the catalogue and confirmed the release while consumers
    /// still routed to its port. A backend with no execution is withdrawn
    /// by the fence, and the release waits for every consumer (#1855).
    #[test]
    fn a_fence_of_the_running_generation_withdraws_a_backend_reported_without_one() {
        use crate::onion::catalog::CatalogBackend;

        let mut desired = crate::council::types::DesiredState::default();
        desired.apps.insert(
            crate::meat::types::AppId::new("web", "default"),
            spec_from_toml("[app.web]\nimage = \"x:1\"\nport = 80\n"),
        );
        let execution = |generation: &str| -> crate::grill::RuntimeExecution {
            serde_json::from_value(serde_json::json!({
                "instance_id": "default__web-0", "generation": generation.repeat(64)
            }))
            .unwrap()
        };
        let (predecessor, running) = (execution("a"), execution("b"));
        desired.endpoint_catalog =
            build_endpoint_catalog(&[], &AggregatedState::default(), &desired)
                .unwrap()
                .into();
        desired
            .endpoint_catalog
            .services
            .get_mut("default__web")
            .unwrap()
            .backends = vec![CatalogBackend {
            execution: Some(predecessor),
            node_id: "a".into(),
            node_ip: "127.0.0.1".parse().unwrap(),
            host_port: 30001,
            healthy: true,
        }];
        // The restarted replica's report names no execution yet.
        let mut app = running_app("default", "web", 30001, true);
        app.execution = None;
        let mut report = report(4000, 0);
        report.running_apps = vec![app];
        let mut reports = AggregatedState::default();
        reports.reports.insert(NodeId::new("a"), report);

        let catalog = build_endpoint_catalog(&[member("a", 1)], &reports, &desired).unwrap();
        let backends = &catalog.services["default__web"].backends;
        assert_eq!(backends.len(), 1);
        assert_eq!(
            backends[0].execution, None,
            "the predecessor's execution was lent to its replacement"
        );

        let retirements = desired
            .producer_retirements
            .plan_retirement("a", &running)
            .unwrap();
        let withdrawn = retirements.withdraw(&catalog);
        assert!(withdrawn.services["default__web"].backends.is_empty());
        let withdrawals = desired
            .endpoint_withdrawals
            .plan_publication(
                &catalog,
                &withdrawn,
                &std::collections::BTreeSet::from(["b".to_string()]),
            )
            .unwrap();
        assert!(
            !retirements.release_confirmed("a", &running, &withdrawals),
            "the release must wait for node b to drop the backend"
        );
    }

    #[test]
    fn build_endpoint_catalog_skips_portless_and_unknown_apps() {
        // A running app with no host port, and one with no desired spec, are
        // both skipped — nothing to resolve.
        let members = vec![member("node-a", 5001)];
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::new(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        let mut ra = report(4000, 100);
        let mut portless = running_app("default", "batch", 0, true);
        portless.port = None;
        ra.running_apps = vec![
            portless,
            running_app("default", "orphan", 30001, true), // no spec
        ];
        reports.reports.insert(NodeId::new("node-a"), ra);

        let desired = crate::council::types::DesiredState::default();
        let catalog = build_endpoint_catalog(&members, &reports, &desired).unwrap();
        assert!(
            catalog.is_empty(),
            "portless and spec-less apps must be skipped"
        );
    }

    #[test]
    fn effective_replicas_prefers_the_autoscale_override() {
        let spec = spec_from_toml("[app.web]\nimage = \"x:1\"\nreplicas = 2\n");
        // No override: the spec's own count.
        assert_eq!(effective_replicas(&spec, None, 5), 2);
        // Override: wins over the spec (L3 — this is how a scale takes
        // effect; the scheduler re-places at the override count).
        assert_eq!(effective_replicas(&spec, Some(4), 5), 4);
    }

    #[test]
    fn effective_replicas_daemonset_fans_out() {
        let spec = spec_from_toml("[app.web]\nimage = \"x:1\"\nreplicas = \"*\"\n");
        assert_eq!(effective_replicas(&spec, None, 3), 3);
    }

    /// #2530: the autoscaler held the rollup store's read lock through one
    /// query per autoscaled app, and the aggregator's ingest and flush
    /// waited behind it. It now queries one snapshot, taken in one
    /// statement, once per metric series, whatever each app's window.
    #[tokio::test]
    async fn the_autoscaler_queries_one_snapshot_per_series_holding_no_lock() {
        use crate::mayo::rollup::{NodeRollup, RollupAggregate, RollupEntry};
        use crate::mayo::rollup_store::RollupStore;

        let dir = tempfile::tempdir().unwrap();
        let mut store = RollupStore::new(dir.path().to_path_buf());
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let entry = |app: &str| RollupEntry {
            metric_name: "process_cpu_percent".to_string(),
            labels: BTreeMap::from([("app".to_string(), app.to_string())]),
            aggregate: RollupAggregate {
                min: 0.0,
                max: 40.0,
                sum: 40.0,
                count: 1,
            },
        };
        store.ingest(&NodeRollup {
            node_id: NodeId::new("n1"),
            timestamp: now.saturating_sub(60),
            entries: vec![entry("prod/web"), entry("prod/api")],
            part: 0,
        });
        let gate = Arc::new(crate::mayo::store::QueryGate::default());
        store.set_query_gate(Arc::clone(&gate));
        let store = Arc::new(tokio::sync::RwLock::new(store));

        let config = |window: &str| {
            let spec = crate::config::app::AutoscaleSpec {
                metric: "cpu".to_string(),
                target: "50%".to_string(),
                min: 1,
                max: 5,
                evaluation_window: Some(window.to_string()),
                cooldown: None,
                scale_down_threshold: None,
            };
            let cpu = Some(crate::config::types::ResourceRange {
                request: 200,
                limit: 1000,
            });
            crate::meat::autoscaler::AutoscaleConfig::from_spec(&spec, cpu, None).unwrap()
        };
        // Two apps on one series, with different windows.
        let apps = [
            (AppId::new("web", "prod"), config("5m")),
            (AppId::new("api", "prod"), config("10m")),
        ];
        let reader = Arc::clone(&store);
        let task = tokio::spawn(async move {
            let apps: Vec<_> = apps.iter().map(|(app, config)| (app, config)).collect();
            apps_metric_utilisation(&reader, &apps, &StartingInstances::default())
                .await
                .values
        });
        gate.entered.notified().await;
        let write =
            tokio::time::timeout(std::time::Duration::from_millis(200), store.write()).await;
        assert!(
            write.is_ok(),
            "the rollup store's writer waited for the query"
        );
        drop(write);
        // One release: a second query (one per app) would park for good.
        gate.release.notify_one();
        let found = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the autoscaler queried more than once for one series")
            .unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found.values().all(|value| (value - 2.0).abs() < 1e-9),
            "{found:?}"
        );
    }

    /// #2722: a one-minute window reads the newest complete minute. That
    /// minute is stamped with its start, a minute or more before `now - 60`,
    /// so a window of stamps after `now - window` never held one.
    ///
    /// #2882: it also reads the minute before that one, which has always
    /// reached the leader, whatever second of the minute it is. The newest
    /// minute may still be on its way; the window must not be empty while
    /// it is. It never reaches three minutes back.
    #[test]
    fn a_one_minute_window_reads_the_newest_complete_minute() {
        let window = std::time::Duration::from_secs(60);
        for second in 0..60 {
            // In the minute that starts at 6000, the newest complete minute
            // is [5940, 6000) and the one before it [5880, 5940).
            let start = rollup_window_start(6000 + second, window);
            assert!(start <= 5940, "at 6000 + {second}: {start}");
            assert!(start <= 5880, "at 6000 + {second}: {start}");
            assert!(start > 5820, "at 6000 + {second}: {start}");
        }
    }

    /// #2882: whatever second of the minute a node's rollup reaches the
    /// leader, and whatever seconds the leader's two ticks a minute fall
    /// on, every tick's window holds a minute the leader already has.
    ///
    /// A node pushes the minute that has just ended once a minute, at a
    /// second set by when it started, and the leader ticks every 30 s, at
    /// seconds set by when it started. With the window counted from `now`,
    /// a node whose rollup landed later in the minute than both ticks was
    /// never seen: its app read as having no data on every tick, for as
    /// long as both processes ran.
    #[test]
    fn every_tick_reads_a_minute_whatever_the_phases() {
        const MINUTE: u64 = 60;
        let window = std::time::Duration::from_secs(60);
        // The newest minute stamp the leader holds at `now`, when each
        // minute's rollup lands `landing` seconds into the next minute.
        let newest_held = |now: u64, landing: u64| -> u64 {
            let aligned = now - now % MINUTE;
            if now % MINUTE >= landing {
                aligned - MINUTE
            } else {
                aligned - 2 * MINUTE
            }
        };
        let base = 100 * MINUTE;
        let mut empty = Vec::new();
        for landing in 0..MINUTE {
            for tick in 0..30 {
                for now in [base + tick, base + tick + 30] {
                    if newest_held(now, landing) < rollup_window_start(now, window) {
                        empty.push((landing, now % MINUTE));
                    }
                }
            }
        }
        assert!(
            empty.is_empty(),
            "{} (landing second, tick second) pairs read an empty window, first {:?}",
            empty.len(),
            empty.first()
        );
    }

    /// A one-minute CPU autoscale config for a 50m app at a 60% target:
    /// the soak's `soak-autoscale`.
    fn soak_autoscale_config() -> crate::meat::autoscaler::AutoscaleConfig {
        let spec = crate::config::app::AutoscaleSpec {
            metric: "cpu".to_string(),
            target: "60%".to_string(),
            min: 1,
            max: 3,
            evaluation_window: Some("60s".to_string()),
            cooldown: Some("60s".to_string()),
            scale_down_threshold: None,
        };
        let cpu = Some(crate::config::types::ResourceRange {
            request: 50,
            limit: 50,
        });
        crate::meat::autoscaler::AutoscaleConfig::from_spec(&spec, cpu, None).unwrap()
    }

    /// A rollup of `default/burner` at 5% of a core, 100% of a 50m request.
    fn burner_rollup(node: &str, timestamp: u64) -> crate::mayo::rollup::NodeRollup {
        use crate::mayo::rollup::{NodeRollup, RollupAggregate, RollupEntry};
        NodeRollup {
            node_id: NodeId::new(node),
            timestamp,
            part: 0,
            entries: vec![RollupEntry {
                metric_name: "process_cpu_percent".to_string(),
                labels: BTreeMap::from([("app".to_string(), "default/burner".to_string())]),
                aggregate: RollupAggregate {
                    min: 5.0,
                    max: 5.0,
                    sum: 5.0,
                    count: 1,
                },
            }],
        }
    }

    /// #2882, through the store: five seconds into a minute the newest
    /// complete minute hasn't reached the leader, only the one before it
    /// has. The app still reads at 100% of its request, not as no data.
    #[tokio::test]
    async fn a_tick_before_the_newest_minute_lands_reads_the_one_before() {
        use crate::mayo::rollup_store::RollupStore;

        let dir = tempfile::tempdir().unwrap();
        let store = tokio::sync::RwLock::new(RollupStore::new(dir.path().to_path_buf()));
        let aligned = 1_796_846_760; // a minute boundary
        // Only the minute before the newest complete one has landed.
        store
            .write()
            .await
            .ingest(&burner_rollup("node-1", aligned - 120));
        let config = soak_autoscale_config();
        let app = AppId::new("burner", "default");
        let reading = apps_metric_utilisation_at(
            &store,
            &[(&app, &config)],
            aligned + 5,
            &StartingInstances::default(),
        )
        .await;
        assert!(reading.error.is_none(), "{reading:?}");
        let value = reading.values.get(&app).copied();
        assert!(
            value.is_some_and(|v| (v - 1.0).abs() < 1e-9),
            "a 50m app at 5% of a core is 100% of its request, read {value:?}"
        );
    }

    /// #2882, end to end from a follower: the burner's node pushes its
    /// rollups late in each minute, 50 s in, through the real rollup
    /// worker and the leader's real aggregator. The leader ticks 20 s into
    /// the next minute, before that minute's push, and still reads the app.
    #[tokio::test]
    async fn a_follower_pushing_late_in_the_minute_is_read_by_an_early_tick() {
        use crate::mayo::rollup_store::RollupStore;
        use crate::mayo::rollup_worker::RollupWorker;
        use crate::mayo::store::MayoStore;
        use crate::mayo::types::{MetricKey, Sample};
        use crate::reporting::aggregator::ReportAggregator;
        use crate::reporting::transport::InMemoryReportingNetwork;

        let follower_addr: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let leader_addr: std::net::SocketAddr = "127.0.0.1:2".parse().unwrap();
        let net = InMemoryReportingNetwork::new();
        let follower_transport = net.register(follower_addr).await;
        let leader_transport = net.register(leader_addr).await;
        let shutdown = CancellationToken::new();

        // The leader: its aggregator ingests into its rollup store.
        let rollup_dir = tempfile::tempdir().unwrap();
        let rollups = Arc::new(tokio::sync::RwLock::new(RollupStore::new(
            rollup_dir.path().to_path_buf(),
        )));
        let (mut aggregator, _view) = ReportAggregator::new(
            leader_transport,
            crate::config::node::ReportingTreeSection::default(),
            shutdown.clone(),
            Some(Arc::clone(&rollups)),
            None,
            None,
        );
        let aggregator = tokio::spawn(async move { aggregator.run().await });

        // The follower: the burner's instance samples 5% of a core every
        // 10 s through the minute before `aligned`.
        let aligned = 1_796_846_760;
        let metrics_dir = tempfile::tempdir().unwrap();
        let mut mayo = MayoStore::new(metrics_dir.path().to_path_buf());
        let key = MetricKey::with_labels(
            "process_cpu_percent",
            BTreeMap::from([
                ("app".to_string(), "default/burner".to_string()),
                ("instance".to_string(), "default__burner-0".to_string()),
            ]),
        );
        for second in (0..60).step_by(10) {
            mayo.insert(&key, Sample::at(aligned - 60 + second, 5.0));
        }
        let (_council_tx, council_rx) = watch::channel(vec![(NodeId::new("node-2"), leader_addr)]);
        let mut worker = RollupWorker::new(
            NodeId::new("node-1"),
            follower_transport,
            Arc::new(tokio::sync::RwLock::new(mayo)),
            council_rx,
            Duration::from_secs(60),
            shutdown.clone(),
        );
        // Its push 50 s into the minute after the one it filled.
        worker.push_rollup_at(aligned + 50).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while rollups.read().await.buffer_len() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the follower's rollup never reached the leader's store"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The leader's tick 20 s into the next minute, before the
        // follower's push of the minute that just ended.
        let config = soak_autoscale_config();
        let app = AppId::new("burner", "default");
        let reading = apps_metric_utilisation_at(
            &rollups,
            &[(&app, &config)],
            aligned + 60 + 20,
            &StartingInstances::default(),
        )
        .await;
        let value = reading.values.get(&app).copied();
        assert!(
            value.is_some_and(|v| (v - 1.0).abs() < 1e-9),
            "the leader read {value:?} for an app burning its whole request"
        );

        shutdown.cancel();
        let _ = aggregator.await;
    }

    /// #2882: an app the autoscaler has no metrics for is reported once,
    /// in the log and as one `autoscale` warning event, after its window
    /// plus the grace; not on every tick. When its metrics come back, one
    /// info event says so.
    #[tokio::test]
    async fn an_app_without_metrics_raises_one_warning_and_one_all_clear() {
        use crate::bun::events::{EventKind, EventSeverity, EventStore};
        use crate::meat::autoscaler::{METRICS_GAP_GRACE, MetricsGapTracker};

        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        let mut gaps = MetricsGapTracker::default();
        let config = soak_autoscale_config();
        let app = AppId::new("burner", "default");
        let start = std::time::Instant::now();
        let grace = config.evaluation_window + METRICS_GAP_GRACE;
        let ticks = grace.as_secs() / 30 + 10;

        // 30 s ticks with no metrics, well past the grace.
        for tick in 0..ticks {
            let now = start + Duration::from_secs(tick * 30);
            note_metrics_gap(&mut gaps, &app, &config, false, now, Some(&events)).await;
        }
        let recorded = events.read().await.recent(100, None, None);
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        let warning = &recorded[0];
        assert_eq!(warning.kind, EventKind::Autoscale);
        assert_eq!(warning.severity, EventSeverity::Warning);
        assert_eq!(warning.app.as_deref(), Some("burner"));
        assert_eq!(warning.namespace.as_deref(), Some("default"));
        assert!(
            warning
                .message
                .contains("no process_cpu_percent for default/burner"),
            "{}",
            warning.message
        );

        // The metrics come back: one info event, then quiet.
        for tick in ticks..ticks + 3 {
            let now = start + Duration::from_secs(tick * 30);
            note_metrics_gap(&mut gaps, &app, &config, true, now, Some(&events)).await;
        }
        let recorded = events.read().await.recent(100, None, None);
        assert_eq!(recorded.len(), 2, "{recorded:?}");
        assert_eq!(recorded[1].kind, EventKind::Autoscale);
        assert_eq!(recorded[1].severity, EventSeverity::Info);
        assert!(
            recorded[1].message.contains("is back"),
            "{}",
            recorded[1].message
        );
    }

    /// The same through the store: a rollup stamped the way a node stamps
    /// the minute that just ended is in a one-minute window.
    ///
    /// The leader's clock is a fixed instant, 30 s into a minute: read from
    /// the wall clock, a run that crossed a minute boundary between stamping
    /// the rollup and reading it moved the window off it (#2955, as #2767).
    #[tokio::test]
    async fn a_one_minute_window_scales_on_the_minute_a_node_just_rolled_up() {
        use crate::mayo::rollup_store::RollupStore;

        let dir = tempfile::tempdir().unwrap();
        let store = tokio::sync::RwLock::new(RollupStore::new(dir.path().to_path_buf()));
        let now = 1_796_846_760 + 30; // a minute boundary, plus 30 s
        // `RollupGenerator` stamps the previous complete minute with its start.
        let newest_minute = now - now % 60 - 60;
        // A minute before the window at ten times the load: read in, it
        // would move the average far off 100% (the window check that
        // `MayoStore::query_avg`'s test made for a path nothing used).
        let mut stale = burner_rollup("n1", newest_minute - 120);
        stale.entries[0].aggregate.sum = 50.0;
        {
            let mut w = store.write().await;
            w.ingest(&stale);
            w.ingest(&burner_rollup("n1", newest_minute));
            w.flush().await.unwrap();
        }
        // The soak's soak-autoscale: 50m, pinned at its limit, over 60 s.
        let config = soak_autoscale_config();
        let app = AppId::new("burner", "default");
        let reading = apps_metric_utilisation_at(
            &store,
            &[(&app, &config)],
            now,
            &StartingInstances::default(),
        )
        .await;
        assert!(reading.error.is_none(), "{reading:?}");
        let value = reading.values.get(&app).copied();
        assert!(
            value.is_some_and(|v| (v - 1.0).abs() < 1e-9),
            "a 50m app at 5% of a core is 100% of its request, read {value:?}"
        );
    }

    /// #634, decision 9: a replica still starting (a JVM warming up) is
    /// left out of the app's average, so a scale-up doesn't feed itself; a
    /// ready one is counted, whatever its load.
    #[test]
    fn the_autoscaler_leaves_starting_instances_out_of_the_average() {
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::new(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        let mut report = report(4000, 100);
        let mut warming = running_app("default", "web", 30001, false);
        warming.instance_id = 1;
        report.running_apps = vec![running_app("default", "web", 30000, true), warming];
        reports.reports.insert(NodeId::new("node-a"), report);
        let starting = StartingInstances::from_reports(&reports);

        let row = |instance: &str, cpu: f64| crate::mayo::rollup_store::ClusterAggregate {
            timestamp: 600,
            metric_name: "process_cpu_percent".into(),
            labels: serde_json::json!({
                "app": "default/web",
                "instance": instance,
                "node": "node-a",
            })
            .to_string(),
            min: cpu,
            max: cpu,
            sum: cpu,
            count: 1,
        };
        let rows = [row("default__web-0", 10.0), row("default__web-1", 90.0)];
        let spec = crate::config::app::AutoscaleSpec {
            metric: "cpu".to_string(),
            target: "50%".to_string(),
            min: 1,
            max: 5,
            evaluation_window: None,
            cooldown: None,
            scale_down_threshold: None,
        };
        let cpu = Some(crate::config::types::ResourceRange {
            request: 100,
            limit: 100,
        });
        let config = crate::meat::autoscaler::AutoscaleConfig::from_spec(&spec, cpu, None).unwrap();
        let app = AppId::new("web", "default");
        let with = app_utilisation(&rows, &app, &config, 0, &StartingInstances::default());
        let without = app_utilisation(&rows, &app, &config, 0, &starting);
        let (AppReading::Value(with), AppReading::Value(without)) = (with, without) else {
            panic!("{with:?} {without:?}");
        };
        assert!(without < with, "{with} {without}");
        assert_eq!(
            AppReading::Value(without),
            app_utilisation(&rows[..1], &app, &config, 0, &StartingInstances::default())
        );

        // Review of #2958: a fleet that's all still starting has metrics,
        // only none the autoscaler counts. That's warming, not a gap: the
        // leader mustn't warn that it can't see the app's usage.
        assert_eq!(
            app_utilisation(&rows[1..], &app, &config, 0, &starting),
            AppReading::Warming
        );
        assert_eq!(
            app_utilisation(&[], &app, &config, 0, &starting),
            AppReading::Nothing
        );
    }

    /// One app's utilisation, read the way the autoscaler reads them all.
    async fn one_app_utilisation(
        store: &tokio::sync::RwLock<crate::mayo::rollup_store::RollupStore>,
        config: &crate::meat::autoscaler::AutoscaleConfig,
        app_id: &AppId,
    ) -> Option<f64> {
        apps_metric_utilisation(store, &[(app_id, config)], &StartingInstances::default())
            .await
            .values
            .get(app_id)
            .copied()
    }

    #[tokio::test]
    async fn app_metric_utilisation_averages_the_app_rows() {
        use crate::mayo::rollup::{NodeRollup, RollupAggregate, RollupEntry};
        use crate::mayo::rollup_store::RollupStore;
        use std::collections::BTreeMap as Map;

        let dir = tempfile::tempdir().unwrap();
        let store = tokio::sync::RwLock::new(RollupStore::new(dir.path().to_path_buf()));
        {
            let now = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            // Two instances, labelled exactly as `mayo::collector` labels them,
            // reporting `process_cpu_percent` (percent of ONE core).
            let entry = |instance: &str, sum: f64, count: u32| {
                let mut labels = Map::new();
                labels.insert("app".to_string(), "prod/web".to_string());
                labels.insert("namespace".to_string(), "prod".to_string());
                labels.insert("instance".to_string(), instance.to_string());
                RollupEntry {
                    metric_name: "process_cpu_percent".to_string(),
                    labels,
                    aggregate: RollupAggregate {
                        min: 0.0,
                        max: sum,
                        sum,
                        count,
                    },
                }
            };
            let rollup = NodeRollup {
                node_id: NodeId::new("n1"),
                timestamp: now.saturating_sub(60),
                part: 0,
                // Instance means: 30% and 50% of a core → 40% on average.
                entries: vec![
                    entry("prod__web-0", 60.0, 2),
                    entry("prod__web-1", 100.0, 2),
                ],
            };
            let mut w = store.write().await;
            w.ingest(&rollup);
            w.flush().await.unwrap();
        }

        // 200m requested = 20% of a core; 40% used → 2.0 utilisation.
        let spec = crate::config::app::AutoscaleSpec {
            metric: "cpu".to_string(),
            target: "50%".to_string(),
            min: 1,
            max: 5,
            evaluation_window: Some("5m".to_string()),
            cooldown: None,
            scale_down_threshold: None,
        };
        let cpu = Some(crate::config::types::ResourceRange {
            request: 200,
            limit: 1000,
        });
        let config = crate::meat::autoscaler::AutoscaleConfig::from_spec(&spec, cpu, None).unwrap();
        let value = one_app_utilisation(&store, &config, &AppId::new("web", "prod")).await;
        assert!(
            value.is_some_and(|v| (v - 2.0).abs() < 1e-9),
            "expected utilisation 2.0 of the request, got {value:?}"
        );

        // Same app name, different namespace → no data (M26).
        assert!(
            one_app_utilisation(&store, &config, &AppId::new("web", "staging"))
                .await
                .is_none()
        );
        // Unknown app → no data.
        assert!(
            one_app_utilisation(&store, &config, &AppId::new("other", "prod"))
                .await
                .is_none()
        );
        // Memory scaling reads a different series, which this store lacks.
        let memory_spec = crate::config::app::AutoscaleSpec {
            metric: "memory".to_string(),
            ..spec
        };
        let memory = Some(crate::config::types::ResourceRange {
            request: 1 << 20,
            limit: 1 << 20,
        });
        let memory_config =
            crate::meat::autoscaler::AutoscaleConfig::from_spec(&memory_spec, None, memory)
                .unwrap();
        assert!(
            one_app_utilisation(&store, &memory_config, &AppId::new("web", "prod"))
                .await
                .is_none()
        );
    }

    // -- plan_scheduling_pass (CP8 reservation cache, daemon, quotas) ---------

    use crate::council::types::DesiredState;
    use crate::meat::quota::{NamespaceQuota, QuotaLedger};
    use crate::meat::types::AppId;

    fn sched_node(name: &str, cpu: u64, labels: BTreeMap<String, String>) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, 8 * 1024 * 1024 * 1024, 0),
            allocated: Resources::default(),
            labels: labels.into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: Default::default(),
        }
    }

    fn app_spec(cpu_request: u64, replicas: u32) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = Replicas::Fixed(replicas);
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu_request,
            limit: cpu_request,
        });
        spec
    }

    /// CP8: two apps that together exceed one node's headroom must NOT both
    /// land on it. The single shared reservation cache makes the second app
    /// see the first app's footprint.
    #[test]
    fn two_apps_do_not_double_book_one_node() {
        // One node with room for exactly one 600m replica (1000m total).
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("solo", 1000, BTreeMap::new()));

        let mut desired = DesiredState::default();
        let a = AppId::new("a", "prod");
        let b = AppId::new("b", "prod");
        desired.apps.insert(a.clone(), app_spec(600, 1));
        desired.apps.insert(b.clone(), app_spec(600, 1));

        let alive = HashSet::from([NodeId::new("solo")]);
        let mut quotas = QuotaLedger::default();
        let decisions = plan_scheduling_pass(&mut cache, &desired, &alive, &mut quotas);

        // App "a" fits; app "b" cannot (600 + 600 > 1000) — exactly one app
        // is placed, the other is refused rather than double-booked.
        assert_eq!(
            decisions.len(),
            1,
            "second app must not double-book: {decisions:?}"
        );
        assert_eq!(decisions[0].app_id, a);
    }

    /// #3099: a move's target must have room for the replica beside what
    /// is committed to it, the labels the app requires, and be known to
    /// the leader at all.
    #[test]
    fn a_move_target_must_fit_the_replica_beside_its_commitments() {
        use super::super::capacity::MoveFitError;
        use crate::meat::filter::NodeRefusal;
        fn refusal(fit: &Result<(), MoveFitError>) -> Option<&NodeRefusal> {
            match fit {
                Err(MoveFitError::Unfit { reason, .. }) => Some(reason),
                _ => None,
            }
        }
        let web = AppId::new("web", "shop");
        let big = AppId::new("big", "shop");
        let mut desired = DesiredState::default();
        desired.apps.insert(web.clone(), app_spec(1000, 1));
        desired
            .scheduling
            .insert(web.clone(), placed_as(&app_spec(1000, 1), &[("n1", 0)]));
        let (cache, _) = three_node_cache();
        assert!(move_fit(cache.clone(), &desired, false, &web, &NodeId::new("n2")).is_ok());

        // n2 is committed to something that leaves it 500m.
        desired.apps.insert(big.clone(), app_spec(3500, 1));
        desired
            .scheduling
            .insert(big.clone(), placed_as(&app_spec(3500, 1), &[("n2", 0)]));
        let refused = move_fit(cache.clone(), &desired, false, &web, &NodeId::new("n2"));
        assert!(
            matches!(refusal(&refused), Some(NodeRefusal::NoRoom { .. })),
            "{refused:?}"
        );
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("node n2 can't take"),
            "names the node"
        );

        // n3 has room for one 3000m replica. A move of another app there,
        // still before activation, already takes it (F2).
        let other = AppId::new("other", "shop");
        desired.apps.insert(other.clone(), app_spec(3000, 1));
        desired
            .scheduling
            .insert(other.clone(), placed_as(&app_spec(3000, 1), &[("n1", 0)]));
        desired.apps.insert(web.clone(), app_spec(1500, 1));
        assert!(move_fit(cache.clone(), &desired, false, &web, &NodeId::new("n3")).is_ok());
        desired.moves.records.insert(
            crate::moves::MoveId(1),
            crate::moves::MoveRecord {
                id: crate::moves::MoveId(1),
                replica: crate::moves::Replica {
                    app: other.clone(),
                    ordinal: 0,
                },
                source: NodeId::new("n1"),
                target: NodeId::new("n3"),
                mode: crate::moves::MoveMode::Cold,
                epoch: 0,
                spec_fingerprint: String::new(),
                phase: crate::moves::MovePhase::Prepared,
                requested_by: "alice".into(),
                requested_at_unix_ms: 1,
                changed_at_unix_ms: 1,
                reason: None,
                stopped_in: None,
                failover: None,
                carries_volumes: false,
                volumes: Vec::new(),
                imported_bytes: 0,
                imported_entries: 0,
                transfer: None,
                sized_volumes: false,
                cause: crate::moves::MoveCause::Operator,
                restore: None,
            },
        );
        assert!(matches!(
            refusal(&move_fit(
                cache.clone(),
                &desired,
                false,
                &web,
                &NodeId::new("n3")
            )),
            Some(NodeRefusal::NoRoom { .. })
        ));
        desired.moves.records.clear();
        desired.apps.insert(web.clone(), app_spec(1000, 1));

        let mut labelled = app_spec(100, 1);
        labelled.placement = Some(toml::from_str("required = [\"zone=east\"]").unwrap());
        desired.apps.insert(web.clone(), labelled);
        assert!(matches!(
            refusal(&move_fit(
                cache.clone(),
                &desired,
                false,
                &web,
                &NodeId::new("n3")
            )),
            Some(NodeRefusal::MissingLabel(_))
        ));
        assert_eq!(
            refusal(&move_fit(
                cache.clone(),
                &desired,
                false,
                &web,
                &NodeId::new("n9")
            )),
            Some(&NodeRefusal::Unreported)
        );
        assert!(matches!(
            move_fit(
                cache,
                &desired,
                false,
                &AppId::new("ghost", "shop"),
                &NodeId::new("n3")
            ),
            Err(MoveFitError::NoApp(_))
        ));
    }

    /// #1682: a proposal's forecast is the placement pass run over its
    /// `after` specs. A scale from 1 to 3 on three nodes places its two new
    /// instances on the two nodes the app isn't on; a scale past the
    /// cluster's room says how many it can't place, and why; nothing is
    /// committed.
    #[test]
    fn a_forecast_places_new_instances_and_counts_what_wont_fit() {
        let web = AppId::new("web", "shop");
        let mut desired = DesiredState::default();
        desired.apps.insert(web.clone(), app_spec(1000, 1));
        desired
            .scheduling
            .insert(web.clone(), placed_as(&app_spec(1000, 1), &[("n1", 0)]));
        let (cache, alive) = three_node_cache();
        let members = PassMembers {
            alive,
            ..PassMembers::default()
        };
        let scaled = |replicas| super::super::capacity::ForecastApp {
            app_id: web.clone(),
            spec: Some(app_spec(1000, replicas)),
            stopped: false,
        };

        let forecast = forecast_pass(cache.clone(), &desired, &members, false, &[scaled(3)]);
        let (app, three) = &forecast[0];
        assert_eq!(app, &web);
        let mut nodes: Vec<&str> = three.nodes.iter().map(|node| node.0.as_str()).collect();
        nodes.sort_unstable();
        assert_eq!(nodes, ["n2", "n3"]);
        assert_eq!(three.unplaced, 0);
        assert_eq!(three.reason, None);

        // Three nodes of 4000m hold twelve 1000m replicas, no more.
        let forecast = forecast_pass(cache, &desired, &members, false, &[scaled(14)]);
        let fourteen = &forecast[0].1;
        assert_eq!(fourteen.nodes.len(), 11);
        assert_eq!(fourteen.unplaced, 2);
        assert!(fourteen.reason.is_some());
        assert_eq!(desired.apps[&web].replicas, Replicas::Fixed(1));
    }

    /// #1682: an app the quota already keeps out isn't this change's
    /// shortfall. Changing its image adds nothing unplaceable, so the
    /// forecast says 0, and rule 3 doesn't hold the proposal for it; asking
    /// for more replicas counts only the new ones.
    #[test]
    fn a_forecast_counts_only_the_quota_shortfall_a_change_adds() {
        let web = AppId::new("web", "prod");
        let mut desired = DesiredState::default();
        desired.namespaces.insert(
            "prod".to_string(),
            crate::config::NamespaceSpec {
                cpu: Some("1000m".to_string()),
                memory: None,
                gpu: None,
                max_apps: None,
                max_replicas: None,
                secret_key: false,
            },
        );
        desired.apps.insert(web.clone(), app_spec(800, 2));
        let (cache, alive) = three_node_cache();
        let members = PassMembers {
            alive,
            ..PassMembers::default()
        };
        let mut quotas = crate::meat::quota::ledger_from_namespaces(&desired.namespaces);
        let plan = plan_pass(&mut cache.clone(), &desired, &members, &mut quotas, false);
        let blocked = plan.quota_blocked.get(&web).cloned().unwrap();
        desired.quota_blocked.insert(web.clone(), blocked);

        let mut new_image = app_spec(800, 2);
        new_image.image = Some("x:2".to_string());
        let changed = |spec| super::super::capacity::ForecastApp {
            app_id: web.clone(),
            spec: Some(spec),
            stopped: false,
        };
        let forecast = forecast_pass(
            cache.clone(),
            &desired,
            &members,
            false,
            &[changed(new_image)],
        );
        assert_eq!(forecast[0].1.unplaced, 0);
        assert_eq!(forecast[0].1.reason, None);
        let forecast = forecast_pass(
            cache,
            &desired,
            &members,
            false,
            &[changed(app_spec(800, 3))],
        );
        assert_eq!(forecast[0].1.unplaced, 1);
    }

    fn placed_on(names: &[&str]) -> Vec<crate::meat::types::Placement> {
        names
            .iter()
            .zip(0..)
            .map(|(name, ordinal)| crate::meat::types::Placement {
                node_id: NodeId::new(*name),
                resources: Resources::new(100, 0, 0),
                ordinal,
            })
            .collect()
    }

    // -- cluster-wide ordinals (#398) ----------------------------------------

    /// Placements of `spec`'s size, as `(node, ordinal)` pairs.
    fn placed_as(spec: &AppSpec, placed: &[(&str, u32)]) -> Vec<crate::meat::types::Placement> {
        placed
            .iter()
            .map(|(name, ordinal)| crate::meat::types::Placement {
                node_id: NodeId::new(*name),
                resources: scheduler_resources(spec),
                ordinal: *ordinal,
            })
            .collect()
    }

    /// Each placement's ordinal, lowest first, with its node.
    fn ordinals_of(decision: &crate::meat::types::SchedulingDecision) -> Vec<(u32, &str)> {
        let mut ordinals: Vec<(u32, &str)> = decision
            .placements
            .iter()
            .map(|p| (p.ordinal, p.node_id.0.as_str()))
            .collect();
        ordinals.sort_unstable();
        ordinals
    }

    fn three_node_cache() -> (ClusterStateCache, HashSet<NodeId>) {
        let mut cache = ClusterStateCache::new();
        for name in ["n1", "n2", "n3"] {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        let alive = ["n1", "n2", "n3"].into_iter().map(NodeId::new).collect();
        (cache, alive)
    }

    /// The tour showed `frontend-0` on all three nodes: each node counted its
    /// own replicas from 0. The leader numbers them across the cluster.
    #[test]
    fn three_replicas_on_three_nodes_take_distinct_ordinals() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 3));
        let (mut cache, alive) = three_node_cache();

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        let ordinals: Vec<u32> = ordinals_of(&decisions[0]).iter().map(|o| o.0).collect();
        assert_eq!(ordinals, [0, 1, 2]);
        let nodes: HashSet<&str> = nodes_of(&decisions[0]).into_iter().collect();
        assert_eq!(nodes.len(), 3, "{decisions:?}");
    }

    #[test]
    fn a_replacement_takes_the_ordinal_its_lost_replica_held() {
        let app = AppId::new("frontend", "default");
        let spec = app_spec(100, 3);
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            app.clone(),
            placed_as(&spec, &[("n1", 0), ("n2", 1), ("n3", 2)]),
        );
        desired.apps.insert(app.clone(), spec);
        // n2 is gone: gossip dropped it and the cache has no report of it.
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n3", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n3")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        let ordinals = ordinals_of(&decisions[0]);
        assert_eq!(ordinals[0], (0, "n1"), "{ordinals:?}");
        assert_eq!(ordinals[2], (2, "n3"), "{ordinals:?}");
        assert_eq!(ordinals[1].0, 1, "{ordinals:?}");
        assert_ne!(ordinals[1].1, "n2", "{ordinals:?}");
    }

    #[test]
    fn a_scale_up_takes_the_lowest_free_ordinals() {
        let app = AppId::new("frontend", "default");
        let spec = app_spec(100, 4);
        let mut desired = DesiredState::default();
        // Ordinal 1's node was lost and decommissioned earlier.
        desired
            .scheduling
            .insert(app.clone(), placed_as(&spec, &[("n1", 0), ("n3", 2)]));
        desired.apps.insert(app.clone(), spec);
        let (mut cache, alive) = three_node_cache();

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        let ordinals = ordinals_of(&decisions[0]);
        let numbers: Vec<u32> = ordinals.iter().map(|o| o.0).collect();
        assert_eq!(numbers, [0, 1, 2, 3], "{ordinals:?}");
        assert_eq!(ordinals[0], (0, "n1"));
        assert_eq!(ordinals[2], (2, "n3"));
    }

    /// With nothing to choose between the replicas (here none is reported
    /// serving; the same holds when all are), a scale-down goes by ordinal.
    #[test]
    fn a_scale_down_retires_the_highest_ordinals() {
        let app = AppId::new("frontend", "default");
        let spec = app_spec(100, 2);
        let mut desired = DesiredState::default();
        // Listed out of order: the planner goes by ordinal, not by position.
        desired.scheduling.insert(
            app.clone(),
            placed_as(&spec, &[("n3", 2), ("n1", 0), ("n2", 1)]),
        );
        desired.apps.insert(app.clone(), spec);
        let (mut cache, alive) = three_node_cache();

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(ordinals_of(&decisions[0]), [(0, "n1"), (1, "n2")]);
    }

    /// #3098: the rule for an app with more placements than it wants is
    /// general, not the drain's own. A plain scale-down keeps the replicas
    /// that serve before lower ordinals that don't, so it never retires a
    /// healthy replica to keep a failing one. The survivors' ordinals then
    /// have a gap, and the next scale-up fills it.
    #[test]
    fn a_scale_down_keeps_serving_replicas_before_lower_ordinals() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            app.clone(),
            placed_as(&app_spec(100, 2), &[("n1", 0), ("n2", 1), ("n3", 2)]),
        );
        desired.apps.insert(app.clone(), app_spec(100, 2));
        let (mut cache, alive) = three_node_cache();
        // Replica 0 is failing its health check; 1 and 2 serve.
        cache.record_serving_instance(&NodeId::new("n2"), &app, 1);
        cache.record_serving_instance(&NodeId::new("n3"), &app, 2);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(ordinals_of(&decisions[0]), [(1, "n2"), (2, "n3")]);

        // Scaled back up to three, the new replica takes the free ordinal 0.
        desired
            .scheduling
            .insert(app.clone(), decisions[0].placements.clone());
        desired.apps.insert(app.clone(), app_spec(100, 3));
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        let numbers: Vec<u32> = ordinals_of(&decisions[0]).iter().map(|o| o.0).collect();
        assert_eq!(numbers, [0, 1, 2]);
    }

    /// A rolling deploy changes the spec, not the placements; a resize is the
    /// one spec change the leader re-plans, and it keeps every ordinal where
    /// it was.
    #[test]
    fn a_resized_app_keeps_every_ordinal_on_its_node() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            app.clone(),
            placed_as(&app_spec(100, 3), &[("n1", 0), ("n2", 1), ("n3", 2)]),
        );
        desired.apps.insert(app.clone(), app_spec(200, 3));
        let (mut cache, alive) = three_node_cache();

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(
            ordinals_of(&decisions[0]),
            [(0, "n1"), (1, "n2"), (2, "n3")]
        );
        assert!(
            decisions[0]
                .placements
                .iter()
                .all(|p| p.resources == scheduler_resources(&app_spec(200, 3)))
        );
    }

    /// A daemon set is re-planned whole when its eligible nodes change. The
    /// nodes it already runs on keep their ordinals; a joining node takes the
    /// lowest free one.
    #[test]
    fn a_daemon_set_keeps_each_nodes_ordinal_when_a_node_joins() {
        let app = AppId::new("agent", "default");
        let mut spec = app_spec(100, 1);
        spec.replicas = Replicas::DaemonSet;
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_as(&spec, &[("n3", 0), ("n1", 1)]));
        desired.apps.insert(app.clone(), spec);
        let (mut cache, alive) = three_node_cache();

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(
            ordinals_of(&decisions[0]),
            [(0, "n3"), (1, "n1"), (2, "n2")]
        );
    }

    /// A volume app returning from a stop gets its old ordinals back on its
    /// home nodes: the leader records the nodes in ordinal order.
    #[test]
    fn a_returning_volume_app_takes_its_ordinals_in_home_order() {
        let (desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(ordinals_of(&decisions[0]), [(0, "home")]);
    }

    fn nodes_of(decision: &crate::meat::types::SchedulingDecision) -> Vec<&str> {
        decision
            .placements
            .iter()
            .map(|p| p.node_id.0.as_str())
            .collect()
    }

    /// `relish stop` keeps the spec but schedules nothing until the next apply.
    #[test]
    fn a_stopped_app_is_scheduled_at_zero_replicas() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 2));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2"]));
        desired.stopped_apps.insert(app.clone());
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1);
        assert!(nodes_of(&decisions[0]).is_empty(), "{decisions:?}");
    }

    fn app_with_volume(cpu_request: u64) -> AppSpec {
        let mut spec = app_spec(cpu_request, 1);
        spec.volumes.push(crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: None,
            size: None,
            holds_devices: false,
        });
        spec
    }

    /// Plan one pass over the `alive` nodes, with no quotas.
    fn provenance_of(
        cache: &mut ClusterStateCache,
        desired: &DesiredState,
        alive: HashSet<NodeId>,
    ) -> PassPlan {
        let members = PassMembers {
            alive,
            ..PassMembers::default()
        };
        plan_pass(cache, desired, &members, &mut QuotaLedger::default(), false)
    }

    /// A placement records why each new replica went where it did, under
    /// the instance it names, and the replicas that stayed aren't decided
    /// again.
    #[test]
    fn a_replacement_records_why_it_went_where_it_did() {
        let app = AppId::new("frontend", "default");
        let spec = app_spec(100, 3);
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            app.clone(),
            placed_as(&spec, &[("n1", 0), ("n2", 1), ("n3", 2)]),
        );
        desired.apps.insert(app.clone(), spec);
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n3", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n4", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n3"), NodeId::new("n4")]);

        let plan = provenance_of(&mut cache, &desired, alive);

        let details = plan.provenance[&app].clone().into_details();
        assert_eq!(details["rule"], "placement.scored");
        assert_eq!(details["wanted"], "3");
        assert_eq!(details["kept"], "2");
        let why = &details["default__frontend-1"];
        assert!(
            why.starts_with("n4: 0 of its replicas there, score "),
            "{why}"
        );
        assert!(why.contains("3 nodes passed the filter"), "{why}");
        assert!(!details.contains_key("default__frontend-0"), "{details:?}");
        let events = provenance_events(plan.provenance);
        assert_eq!(
            events[0].message,
            "placed default/frontend: default__frontend-1 on n4"
        );
    }

    #[test]
    fn a_daemon_set_records_its_nodes_without_scores() {
        let app = AppId::new("agent", "default");
        let mut spec = app_spec(100, 1);
        spec.replicas = Replicas::DaemonSet;
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec);
        let (mut cache, alive) = three_node_cache();

        let plan = provenance_of(&mut cache, &desired, alive);

        let details = plan.provenance[&app].clone().into_details();
        assert_eq!(details["rule"], "placement.daemon");
        assert_eq!(details["eligible"], "3");
        let nodes: HashSet<&str> = (0..3)
            .map(|ordinal| details[&format!("default__agent-{ordinal}")].as_str())
            .collect();
        assert_eq!(nodes, HashSet::from(["n1", "n2", "n3"]));
    }

    #[test]
    fn a_returning_volume_app_records_its_volume_home() {
        let (desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let plan = provenance_of(&mut cache, &desired, alive);

        let details = plan.provenance[&AppId::new("db", "default")]
            .clone()
            .into_details();
        assert_eq!(details["rule"], "placement.volume_home");
        assert_eq!(details["default__db-0"], "home: holds its volumes");
    }

    /// #2121 (maintainer decision, 9 December 2026): copies a scale-down
    /// leaves behind are flagged. The pass that scales a volume app from
    /// three replicas to one keeps one node as its volume home, so the
    /// other two copies read as left behind, which `relish volumes
    /// --orphaned` and `relish wtf` report and `relish volumes delete` may
    /// remove. The node it keeps still claims its copy.
    #[test]
    fn a_scale_down_leaves_the_dropped_replicas_volumes_behind() {
        use crate::bun::volume_retirement::{
            Unclaimed, VolumeClaim, VolumeOwnership, volume_ownership,
        };
        let app = AppId::new("db", "default");
        let mut spec = app_with_volume(100);
        spec.replicas = Replicas::Fixed(3);
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            app.clone(),
            placed_as(&spec, &[("n1", 0), ("n2", 1), ("n3", 2)]),
        );
        spec.replicas = Replicas::Fixed(1);
        desired.apps.insert(app.clone(), spec.clone());
        let (mut cache, alive) = three_node_cache();

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        let decision = decisions
            .iter()
            .find(|decision| decision.app_id == app)
            .expect("the scale-down is a decision");
        desired
            .scheduling
            .insert(app.clone(), decision.placements.clone());

        let homes: Vec<String> = volume_homes(&desired, &app, &spec)
            .into_iter()
            .map(|node| node.0)
            .collect();
        assert_eq!(homes.len(), 1, "{homes:?}");
        let kept = homes[0].clone();
        let evidence = crate::bun::diagnostics::DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            app: "db".into(),
            namespace: "default".into(),
            desired_replicas: 1,
            scheduled_replicas: 1,
            placements: BTreeMap::from([(kept.clone(), 1)]),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem::None,
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            volume_homes: homes.clone(),
            managed_volumes: crate::bun::volume_retirement::declared_managed_volumes(&spec),
            stopped: false,
            owner: None,
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        };
        for node in ["n1", "n2", "n3"] {
            let ownership = volume_ownership(
                std::slice::from_ref(&evidence),
                node,
                "default",
                "db",
                "/data",
            );
            if node == kept {
                assert_eq!(
                    ownership,
                    VolumeOwnership::Claimed(VolumeClaim::Placed {
                        node: node.to_string()
                    })
                );
            } else {
                assert_eq!(
                    ownership,
                    VolumeOwnership::Unclaimed(Unclaimed::LeftBehind {
                        homes: homes.clone()
                    }),
                    "{node}"
                );
            }
        }
    }

    #[test]
    fn a_converged_app_records_no_decision() {
        let app = AppId::new("frontend", "default");
        let spec = app_spec(100, 3);
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            app.clone(),
            placed_as(&spec, &[("n1", 0), ("n2", 1), ("n3", 2)]),
        );
        desired.apps.insert(app, spec);
        let (mut cache, alive) = three_node_cache();

        let plan = provenance_of(&mut cache, &desired, alive);

        assert!(plan.decisions.is_empty());
        assert!(plan.provenance.is_empty());
    }

    #[test]
    fn a_shortfall_start_records_its_reason_and_a_clear_records_none() {
        let app = AppId::new("web", "default");
        let short = crate::meat::types::Unschedulable {
            placed: 1,
            wanted: 3,
            reason: crate::meat::types::UnplacedReason::NoRoom,
        };
        let events = shortfall_events(
            &[
                ShortfallChange::Started(app.clone(), short),
                ShortfallChange::Changed(app.clone(), short),
                ShortfallChange::Cleared(app.clone()),
            ],
            &DesiredState::default(),
            &HashSet::new(),
            &BTreeMap::new(),
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].details["rule"], "placement.short");
        assert_eq!(events[0].details["reason"], "no_room");
        assert_eq!(events[0].details["placed"], "1");
        assert_eq!(events[0].details["wanted"], "3");
        assert!(!events[0].details.contains_key("unreachable"));
        assert!(events[1].details.is_empty());
    }

    /// #2867: `ledger` is pinned to gym-3, which has dropped out of gossip.
    /// The scheduler keeps its replica there, since no other node has its
    /// labels, and records it as short. The timeline's event says it's
    /// unknown on gym-3, with why it can't move as the detail. `web`, short
    /// beyond what gym-3 holds, still says it can't place every replica.
    #[test]
    fn a_shortfall_kept_on_an_unreachable_node_reads_as_unknown() {
        let ledger = AppId::new("ledger", "default");
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(ledger.clone(), placed_on(&["gym-3"]));
        desired
            .scheduling
            .insert(web.clone(), placed_on(&["gym-1", "gym-3"]));
        let alive = HashSet::from([NodeId::new("gym-1"), NodeId::new("gym-2")]);
        let labels = |placed, wanted| crate::meat::types::Unschedulable {
            placed,
            wanted,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch,
        };
        let events = shortfall_events(
            &[
                ShortfallChange::Started(ledger, labels(0, 1)),
                ShortfallChange::Started(web, labels(1, 3)),
            ],
            &desired,
            &alive,
            &BTreeMap::new(),
        );
        assert_eq!(
            events[0].message,
            "default/ledger is unknown: 1 replica on gym-3, which the leader can't reach; \
             can't move it elsewhere: no ready node has its required labels"
        );
        assert_eq!(events[0].details["rule"], "placement.short");
        assert_eq!(events[0].details["unreachable"], "gym-3");
        assert_eq!(events[0].details["reason"], "no_label_match");
        assert_eq!(
            events[1].message,
            "cannot place every replica of default/web: placed 1 of 3 replicas: no ready node \
             has its required labels"
        );
        assert!(!events[1].details.contains_key("unreachable"));
    }

    #[test]
    fn a_quota_block_is_recorded_once_when_it_starts() {
        let app = AppId::new("web", "default");
        let error = crate::meat::quota::QuotaError::MaxAppsExceeded {
            namespace: "default".to_string(),
            current: 4,
            limit: 4,
        };
        let planned = BTreeMap::from([(app.clone(), error.clone())]);
        let events = quota_blocked_events(&HashMap::new(), &planned);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["rule"], "placement.quota_blocked");
        assert_eq!(events[0].details["reason"], error.to_string());
        let recorded = HashMap::from([(app, error)]);
        assert!(quota_blocked_events(&recorded, &planned).is_empty());
    }

    fn stopped_and_applied_again(spec: AppSpec) -> (DesiredState, ClusterStateCache) {
        let app = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec);
        // `relish stop` committed an empty decision, then `apply` cleared
        // the stop mark.
        desired.scheduling.insert(app.clone(), Vec::new());
        desired
            .last_placed_nodes
            .insert(app, [(0, NodeId::new("home"))].into());
        // `home`, where the app last ran, is the fuller node, so placement
        // left to itself (spread, the default) would choose `busy`: only the
        // volume brings the app back home (#2859).
        let mut cache = ClusterStateCache::new();
        let mut busy = sched_node("busy", 4000, BTreeMap::new());
        busy.allocated = Resources::new(2000, 0, 0);
        cache.set_node(busy);
        let mut home = sched_node("home", 4000, BTreeMap::new());
        home.allocated = Resources::new(3000, 0, 0);
        cache.set_node(home);
        (desired, cache)
    }

    /// V02 soak on 9e6a6b6: a marker written into `vol-persist`'s managed
    /// volume was gone after `relish stop` and `apply`. The stop cleared the
    /// app's placements, so the redeploy went wherever the scheduler liked,
    /// onto a node with a new, empty volume. The data was still on the old
    /// node.
    #[test]
    fn a_volume_app_comes_back_on_the_node_that_holds_its_volume() {
        let (desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["home"]);
    }

    /// Placing it elsewhere would hand it an empty volume, so an app whose
    /// home is alive but full waits for room there instead.
    #[test]
    fn a_volume_app_waits_for_room_on_the_node_that_holds_its_volume() {
        let (desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let mut full = sched_node("home", 4000, BTreeMap::new());
        full.allocated = Resources::new(4000, 0, 0);
        cache.set_node(full);
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// Two replicas whose volumes both live on one node that now has room
    /// for only one: each fits alone, but not together. Placing both would
    /// over-commit the node, which then refuses one replica for good. The
    /// app waits for room instead.
    #[test]
    fn a_volume_app_with_two_replicas_on_one_home_waits_until_both_fit() {
        let mut spec = app_with_volume(100);
        spec.replicas = Replicas::Fixed(2);
        let (mut desired, mut cache) = stopped_and_applied_again(spec);
        desired.last_placed_nodes.insert(
            AppId::new("db", "default"),
            [(0, NodeId::new("home")), (1, NodeId::new("home"))].into(),
        );
        let mut tight = sched_node("home", 4000, BTreeMap::new());
        tight.allocated = Resources::new(3850, 0, 0);
        cache.set_node(tight);
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// A deploy that drops `[autoscale]` between the autoscaler's read and
    /// its write makes the council refuse the override. Nothing scaled, so
    /// the tracker must not start a cooldown or record the new count.
    #[test]
    fn a_refused_autoscale_override_starts_no_cooldown() {
        use crate::meat::autoscaler::{AutoscaleDecision, AutoscaleTracker};
        let app = AppId::new("web", "default");
        let mut tracker = AutoscaleTracker::default();
        tracker.get_or_insert(&app, 2);
        let decision = AutoscaleDecision {
            app_id: app.clone(),
            from: 2,
            to: 4,
            reason: "cpu".into(),
        };
        let now = std::time::Instant::now();

        record_autoscale_write(
            &mut tracker,
            &decision,
            now,
            Ok(CouncilResponse::Refused {
                reason: "app web doesn't autoscale".into(),
            }),
        );
        let state = tracker.get_or_insert(&app, 2);
        assert_eq!(state.current_replicas, 2);
        assert_eq!(state.last_scale_event, None);

        record_autoscale_write(
            &mut tracker,
            &decision,
            now,
            Ok(CouncilResponse::Applied { log_index: 9 }),
        );
        let state = tracker.get_or_insert(&app, 2);
        assert_eq!(state.current_replicas, 4);
        assert_eq!(state.last_scale_event, Some(now));
    }

    /// Retire `node` the way `relish decommission-node` does.
    fn decommission(desired: &mut DesiredState, node: &str) {
        desired.security_state.crl.retired_nodes.insert(
            node.into(),
            crate::cluster::retirement::NodeRetirement {
                node_id: node.into(),
                retired_by: "operator".into(),
                reason: "disk died".into(),
                retired_at_unix_ms: 30,
                released_placements: Default::default(),
                released_registry_writers: Default::default(),
                released_node_fault: None,
                released_endpoint_consumer: false,
                held_copies_lost: Vec::new(),
            },
        );
    }

    /// #423: a home that left gossip, went Dead, or was reaped from the
    /// member table entirely is usually a node restarting or rebooting, with
    /// its data on disk. The app waits for it rather than starting elsewhere
    /// on an empty volume.
    #[test]
    fn a_volume_app_waits_while_the_node_that_holds_its_volume_is_out_of_the_cluster() {
        let (desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let alive = HashSet::from([NodeId::new("busy")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// #657 review, R2-1: a move released because its target went down
    /// stops holding the replica, but a volume app still waits for the node
    /// that holds its data: a release never lets it start elsewhere on an
    /// empty volume while that node might be alive.
    #[test]
    fn a_volume_app_whose_move_was_released_still_waits_for_its_home() {
        let (mut desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let app = AppId::new("db", "default");
        desired.scheduling.insert(
            app.clone(),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("home"),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        );
        let replica = crate::moves::Replica {
            app: app.clone(),
            ordinal: 0,
        };
        desired.moves.records.insert(
            crate::moves::MoveId(1),
            crate::moves::MoveRecord {
                id: crate::moves::MoveId(1),
                replica: replica.clone(),
                source: NodeId::new("busy"),
                target: NodeId::new("home"),
                mode: crate::moves::MoveMode::Cold,
                epoch: 0,
                spec_fingerprint: String::new(),
                phase: crate::moves::MovePhase::Released,
                carries_volumes: false,
                volumes: Vec::new(),
                requested_by: "alice".into(),
                cause: crate::moves::MoveCause::Operator,
                requested_at_unix_ms: 1,
                changed_at_unix_ms: 2,
                imported_bytes: 0,
                imported_entries: 0,
                transfer: None,
                sized_volumes: false,
                reason: Some("target home is down".into()),
                stopped_in: Some(crate::moves::MovePhase::ActivationAuthorised),
                failover: None,
                restore: None,
            },
        );
        desired.moves.epochs.insert(replica.clone(), 1);
        assert!(!desired.moves.holds(&replica));
        // `home` is out of the cluster; only `busy` is alive.
        let alive = HashSet::from([NodeId::new("busy")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(
            decisions.iter().all(|decision| decision
                .placements
                .iter()
                .all(|placement| placement.node_id == NodeId::new("home"))),
            "{decisions:?}"
        );
    }

    /// Decommissioning the home node is the operator saying its data is
    /// gone: that, and only that, lets the app start somewhere else.
    #[test]
    fn a_volume_app_whose_node_was_decommissioned_is_placed_elsewhere() {
        let (mut desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        decommission(&mut desired, "home");
        let alive = HashSet::from([NodeId::new("busy")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["busy"]);
    }

    /// #423: the tester's case. `systemctl restart bun` announces Left, and
    /// a running volume app's placement must survive it, Suspect and Dead
    /// alike, until the node comes back.
    #[test]
    fn a_running_volume_app_keeps_its_placement_while_its_node_restarts() {
        let (mut desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let app = AppId::new("db", "default");
        desired.scheduling.insert(app, placed_on(&["home"]));
        let alive = HashSet::from([NodeId::new("busy")]);

        for suspect in [HashSet::new(), HashSet::from([NodeId::new("home")])] {
            let decisions = plan_scheduling_pass_with_dns(
                &mut cache,
                &desired,
                &alive,
                &suspect,
                &mut QuotaLedger::default(),
                false,
                &HashSet::new(),
            );
            assert!(decisions.is_empty(), "{decisions:?}");
        }

        decommission(&mut desired, "home");
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(nodes_of(&decisions[0]), ["busy"]);
    }

    /// #423 meets #432: home has just come back from a restart and its
    /// first report doesn't list db yet. db keeps its placement, and the
    /// room it is about to take again is rebuilt from the commitment, so
    /// another app can't claim it in the meantime.
    #[test]
    fn a_restarted_home_keeps_room_for_the_volume_app_it_hasnt_reported_yet() {
        let db = AppId::new("db", "default");
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(db.clone(), app_with_volume(600));
        desired.scheduling.insert(
            db.clone(),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("home"),
                resources: Resources::new(600, 0, 0),
                ordinal: 0,
            }],
        );
        desired
            .last_placed_nodes
            .insert(db.clone(), [(0, NodeId::new("home"))].into());
        desired.apps.insert(web.clone(), app_spec(600, 1));
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("home", 1000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.iter().all(|d| d.app_id != db), "{decisions:?}");
        assert!(decisions.iter().all(|d| d.app_id != web), "{decisions:?}");
        let home = cache.get_node(&NodeId::new("home")).unwrap();
        assert_eq!(home.allocated.cpu_millicores, 600);
    }

    /// Each replica of a volume app has its own volume on its own node, so
    /// losing one node must not start a fresh replica on an empty volume
    /// either; the others keep serving.
    #[test]
    fn a_volume_replica_on_a_departed_node_is_not_replaced() {
        let app = AppId::new("db", "default");
        let mut spec = app_with_volume(100);
        spec.replicas = Replicas::Fixed(2);
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec);
        desired.scheduling.insert(app, placed_on(&["n1", "n2"]));
        let mut cache = ClusterStateCache::new();
        for name in ["n1", "n3"] {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n3")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// Without a managed volume there's nothing to go back for.
    #[test]
    fn an_app_without_a_volume_is_placed_by_score_after_a_stop() {
        let (desired, mut cache) = stopped_and_applied_again(app_spec(100, 1));
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["busy"]);
    }

    /// V02 FINAL on ff854cb: `vol-persist` lost its marker again. Between
    /// the stop and the apply, the home node's report worker timed out for
    /// over 30 seconds. The leader kept the node's last state report but
    /// marked it stale and dropped its readiness, so the home looked "not
    /// ready" and was dropped as if it were gone. The node was alive the
    /// whole time, with the data on it.
    #[test]
    fn a_volume_app_waits_while_the_node_that_holds_its_volume_reports_stale() {
        let (desired, _) = stopped_and_applied_again(app_with_volume(100));
        let members = vec![member("busy", 1), member("home", 2)];
        let mut reports = AggregatedState::default();
        reports
            .reports
            .insert(NodeId::new("busy"), report(4000, 3000));
        reports.reports.insert(NodeId::new("home"), report(4000, 0));
        reports
            .readiness
            .insert(NodeId::new("busy"), readiness("busy", true));
        reports.stale_nodes.insert(NodeId::new("home"));
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);
        reports.receive_deadlines = reports
            .reports
            .keys()
            .map(|node| {
                (
                    node.clone(),
                    tokio::time::Instant::now() + Duration::from_secs(30),
                )
            })
            .collect();
        let mut cache = build_cluster_cache(&members, &reports);
        let unheard = unheard_nodes(&alive, &reports, Duration::from_secs(300));

        let decisions = plan_scheduling_pass_with_dns(
            &mut cache,
            &desired,
            &alive,
            &HashSet::new(),
            &mut QuotaLedger::default(),
            false,
            &unheard,
        );

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// Reports from two ready nodes with 4000m each, `full` holding all of
    /// its CPU in task attempts and executor leases, `idle` holding nothing.
    fn job_filled_and_idle_reports() -> (Vec<MembershipSnapshot>, AggregatedState) {
        let members = vec![member("full", 1), member("idle", 2)];
        let mut reports = AggregatedState::default();
        let mut full = report(4000, 0);
        full.job_reservations = crate::reporting::types::JobReservations {
            cpu_millicores: 4000,
            memory_bytes: 1 << 30,
        };
        reports.reports.insert(NodeId::new("full"), full);
        reports.reports.insert(NodeId::new("idle"), report(4000, 0));
        for name in ["full", "idle"] {
            reports
                .readiness
                .insert(NodeId::new(name), readiness(name, true));
            reports.capabilities.insert(
                NodeId::new(name),
                crate::reporting::types::NodeCapabilityReport {
                    node_id: NodeId::new(name),
                    capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
                    egress_enforcement: Vec::new(),
                    egress_degraded: false,
                    egress_affected_workloads: Vec::new(),
                },
            );
        }
        reports.receive_deadlines = reports
            .reports
            .keys()
            .map(|node| {
                (
                    node.clone(),
                    tokio::time::Instant::now() + Duration::from_secs(30),
                )
            })
            .collect();
        (members, reports)
    }

    /// Job attempts and executors lease from the same node budget as app
    /// replicas. The leader used to see only app requests, so it put a
    /// replica on a node jobs had filled, where it could never start.
    #[test]
    fn app_replica_avoids_a_node_whose_budget_is_held_by_job_leases() {
        let (members, reports) = job_filled_and_idle_reports();
        let mut cache = build_cluster_cache(&members, &reports);
        assert_eq!(
            cache
                .get_node(&NodeId::new("full"))
                .unwrap()
                .allocated
                .cpu_millicores,
            4000,
            "job leases count as allocated"
        );
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(AppId::new("web", "default"), app_spec(1000, 1));
        let alive = HashSet::from([NodeId::new("full"), NodeId::new("idle")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["idle"]);
    }

    /// Reports where job work fills both `full` and `idle`.
    fn job_filled_reports() -> (Vec<MembershipSnapshot>, AggregatedState) {
        let (members, mut reports) = job_filled_and_idle_reports();
        let idle = reports.reports.get_mut(&NodeId::new("idle")).unwrap();
        idle.job_reservations = crate::reporting::types::JobReservations {
            cpu_millicores: 4000,
            memory_bytes: 1 << 30,
        };
        (members, reports)
    }

    fn both_alive() -> PassMembers {
        PassMembers {
            alive: HashSet::from([NodeId::new("full"), NodeId::new("idle")]),
            ..PassMembers::default()
        }
    }

    /// #1967: the 0.3.0 rehearsal's job campaign filled every node with
    /// executors, and the leader left `redis` unplaced ("no node that can
    /// run it has room") for the whole settle window. With no free room
    /// anywhere, the yield pass places the app on room job work holds, and
    /// only up to what that frees.
    #[test]
    fn with_every_node_full_of_jobs_an_app_is_placed_where_jobs_yield() {
        let (members, reports) = job_filled_reports();
        let mut cache = build_cluster_cache(&members, &reports);
        let mut desired = DesiredState::default();
        let app = AppId::new("redis", "default");
        // Three replicas of 3000m: two nodes of 4000m fit only two.
        desired.apps.insert(app.clone(), app_spec(3000, 3));

        let plan = plan_pass(
            &mut cache,
            &desired,
            &both_alive(),
            &mut QuotaLedger::default(),
            false,
        );

        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        let mut nodes = nodes_of(&plan.decisions[0]);
        nodes.sort();
        assert_eq!(nodes, ["full", "idle"]);
        assert_eq!(plan.unschedulable[&app].placed, 2);
        let details = plan.provenance[&app].clone().into_details();
        assert_eq!(details["rule"], "placement.jobs_yield_to_apps");
        assert_eq!(details["yielded"], "2");
        assert_eq!(
            cache
                .get_node(&NodeId::new("full"))
                .unwrap()
                .allocated
                .cpu_millicores,
            7000,
            "job work's reservations count as allocated again after the pass"
        );
    }

    /// Room apps hold doesn't yield: a node full of apps is still no room.
    #[test]
    fn a_node_full_of_apps_is_still_no_room() {
        let (members, mut reports) = job_filled_and_idle_reports();
        for node in ["full", "idle"] {
            let report = reports.reports.get_mut(&NodeId::new(node)).unwrap();
            report.job_reservations = Default::default();
            report.resource_usage.cpu_used_millicores = 4000;
        }
        let mut cache = build_cluster_cache(&members, &reports);
        let mut desired = DesiredState::default();
        let app = AppId::new("redis", "default");
        desired.apps.insert(app.clone(), app_spec(1000, 1));

        let plan = plan_pass(
            &mut cache,
            &desired,
            &both_alive(),
            &mut QuotaLedger::default(),
            false,
        );

        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
        assert_eq!(
            plan.unschedulable[&app].reason,
            crate::meat::types::UnplacedReason::NoRoom
        );
    }

    /// A node that refused the app outright (its claim lapsed, or apps hold
    /// its room) has nothing to yield, so the yield pass looks elsewhere.
    #[test]
    fn a_node_that_refused_the_app_sits_out_the_yield_pass() {
        let (members, mut reports) = job_filled_reports();
        reports
            .reports
            .get_mut(&NodeId::new("full"))
            .unwrap()
            .capacity_refusals
            .push(refused("redis", &[0]));
        let mut desired = DesiredState::default();
        let app = AppId::new("redis", "default");
        desired.apps.insert(app.clone(), app_spec(1000, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["full"]));
        let mut cache = build_cluster_cache(&members, &reports);

        let plan = plan_pass(
            &mut cache,
            &desired,
            &both_alive(),
            &mut QuotaLedger::default(),
            false,
        );

        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        assert_eq!(nodes_of(&plan.decisions[0]), ["idle"]);
        assert!(
            cache.get_node(&NodeId::new("full")).unwrap().ready,
            "the node sat out one pass, not for good"
        );
    }

    /// A placement the node refuses for lack of capacity moves: holding it
    /// there would leave the replica down while another node sits idle.
    #[test]
    fn capacity_refusal_from_the_agent_moves_the_replica() {
        let (members, mut reports) = job_filled_and_idle_reports();
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["full"]));
        // The node had room when the replica was placed; jobs took it since.
        reports
            .reports
            .get_mut(&NodeId::new("full"))
            .unwrap()
            .job_reservations = Default::default();
        let alive = HashSet::from([NodeId::new("full"), NodeId::new("idle")]);
        let mut cache = build_cluster_cache(&members, &reports);
        assert!(
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default())
                .is_empty(),
            "a placement nobody refused stays where it is"
        );

        let (_, filled) = job_filled_and_idle_reports();
        reports = filled;
        reports
            .reports
            .get_mut(&NodeId::new("full"))
            .unwrap()
            .capacity_refusals
            .push(refused("web", &[0]));
        let mut cache = build_cluster_cache(&members, &reports);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["idle"]);
    }

    /// A node's refusal to start `ordinals` of `app_name` in `default`.
    fn refused(app_name: &str, ordinals: &[u32]) -> crate::reporting::types::CapacityRefusal {
        crate::reporting::types::CapacityRefusal {
            app_name: app_name.to_string(),
            namespace: "default".to_string(),
            ordinals: ordinals.to_vec(),
        }
    }

    /// `frontend`'s replicas `running` already run on the job-filled node
    /// `full`, where all `replicas` are committed, and `full` reports that
    /// it couldn't start `refused_ordinals`.
    fn frontend_refused_on_the_full_node(
        replicas: u32,
        running: &[u32],
        refused_ordinals: &[u32],
    ) -> (DesiredState, ClusterStateCache, HashSet<NodeId>) {
        let (members, mut reports) = job_filled_and_idle_reports();
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, replicas));
        let full_node = vec!["full"; replicas as usize];
        desired.scheduling.insert(app, placed_on(&full_node));
        let full = reports.reports.get_mut(&NodeId::new("full")).unwrap();
        for &ordinal in running {
            let mut replica = running_app("default", "frontend", 30000 + ordinal as u16, true);
            replica.instance_id = ordinal;
            full.running_apps.push(replica);
        }
        if !refused_ordinals.is_empty() {
            full.capacity_refusals
                .push(refused("frontend", refused_ordinals));
        }
        let alive = HashSet::from([NodeId::new("full"), NodeId::new("idle")]);
        (desired, build_cluster_cache(&members, &reports), alive)
    }

    /// #967, #971: candidate 7's jobs soak. Two replicas already run on a
    /// node that job leases have since filled, and the third, added beside
    /// them, is refused. The node reports the refusal while its deploy backs
    /// off, so the leader re-places that replica on the node with room
    /// rather than calling it converged with a replica that can never start.
    /// The two running replicas stay: moving them would restart healthy
    /// workloads to make room for one that never started.
    #[test]
    fn a_refusal_to_add_a_replica_beside_running_ones_moves_only_that_replica() {
        let (desired, mut cache, alive) = frontend_refused_on_the_full_node(3, &[1, 2], &[0]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(
            ordinals_of(&decisions[0]),
            [(0, "idle"), (1, "full"), (2, "full")]
        );
    }

    /// A refused rolling replacement names every ordinal the node runs:
    /// none of them can run the new spec there, so they all move, even
    /// though the old replicas are still running.
    #[test]
    fn a_refused_rolling_replacement_moves_every_replica_it_names() {
        let (desired, mut cache, alive) = frontend_refused_on_the_full_node(2, &[0, 1], &[0, 1]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(ordinals_of(&decisions[0]), [(0, "idle"), (1, "idle")]);
    }

    /// Once the refused replica has moved, the refusal names nothing the
    /// node still holds, so the next pass leaves the app alone.
    #[test]
    fn a_refusal_for_a_replica_that_already_moved_changes_nothing() {
        let (mut desired, mut cache, alive) = frontend_refused_on_the_full_node(3, &[1, 2], &[0]);
        desired.scheduling.insert(
            AppId::new("frontend", "default"),
            placed_as(&app_spec(100, 3), &[("idle", 0), ("full", 1), ("full", 2)]),
        );

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// #971: with no other node to take the refused replica, it stays
    /// committed where it was, the running replicas stay too, and the
    /// shortfall is news once: the next pass, with the same refusal still
    /// standing, has nothing new to log.
    #[test]
    fn a_standing_refusal_with_nowhere_to_go_is_logged_once() {
        let (mut desired, mut cache, alive) = frontend_refused_on_the_full_node(3, &[1, 2], &[0]);
        // Job leases fill the other node too.
        let mut idle = cache.get_node(&NodeId::new("idle")).cloned().unwrap();
        idle.allocated = idle.allocatable;
        cache.set_node(idle);
        let members = PassMembers {
            alive,
            ..PassMembers::default()
        };
        let mut first_cache = cache.clone();

        let first = plan_pass(
            &mut first_cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert!(first.decisions.is_empty(), "{:?}", first.decisions);
        let short = first
            .unschedulable
            .get(&AppId::new("frontend", "default"))
            .copied()
            .expect("the refused replica has no node");
        assert_eq!((short.placed, short.wanted), (2, 3));
        assert_eq!(
            shortfall_changes(&desired.unschedulable, &first.unschedulable, &desired).len(),
            1
        );

        desired.unschedulable = first.unschedulable.clone().into_iter().collect();
        let second = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert!(second.decisions.is_empty(), "{:?}", second.decisions);
        assert!(
            shortfall_changes(&desired.unschedulable, &second.unschedulable, &desired).is_empty(),
            "a refusal that still stands is not news"
        );
    }

    proptest::proptest! {
        /// #971: whichever replicas a node refuses, those and only those
        /// leave it. The rest stay where they run.
        #[test]
        fn a_refusal_moves_exactly_the_refused_replicas(
            replicas in 1u32..6,
            refused_mask in 1u32..64,
        ) {
            let refused: Vec<u32> = (0..replicas)
                .filter(|ordinal| refused_mask & (1 << ordinal) != 0)
                .collect();
            proptest::prop_assume!(!refused.is_empty());
            let running: Vec<u32> = (0..replicas)
                .filter(|ordinal| !refused.contains(ordinal))
                .collect();
            let (desired, mut cache, alive) =
                frontend_refused_on_the_full_node(replicas, &running, &refused);

            let decisions =
                plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

            proptest::prop_assert_eq!(decisions.len(), 1);
            let expected: Vec<(u32, &str)> = (0..replicas)
                .map(|ordinal| {
                    let node = if refused.contains(&ordinal) { "idle" } else { "full" };
                    (ordinal, node)
                })
                .collect();
            proptest::prop_assert_eq!(ordinals_of(&decisions[0]), expected);
        }
    }

    /// A node mid-upgrade is cordoned, which the cache records as not
    /// ready. That's a reason to put nothing new on it, not to start its
    /// volume app somewhere else on an empty volume.
    #[test]
    fn a_volume_app_waits_while_the_node_that_holds_its_volume_is_not_ready() {
        let (desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let mut unready = sched_node("home", 4000, BTreeMap::new());
        unready.ready = false;
        cache.set_node(unready);
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// The same stall must not move a running volume app either: its
    /// replacement would start on an empty volume while the data sits on
    /// the node it left.
    #[test]
    fn a_running_volume_app_stays_on_its_node_while_that_node_is_not_ready() {
        let (mut desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let app = AppId::new("db", "default");
        desired.scheduling.insert(app, placed_on(&["home"]));
        let mut unready = sched_node("home", 4000, BTreeMap::new());
        unready.ready = false;
        cache.set_node(unready);
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");

        // Gone from gossip is usually a restart (#423): it still stays.
        let alive = HashSet::from([NodeId::new("busy")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert!(decisions.is_empty(), "{decisions:?}");
    }

    fn app_with_host_path(cpu_request: u64) -> AppSpec {
        let mut spec = app_spec(cpu_request, 1);
        spec.volumes.push(crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: Some("/srv/data".into()),
            size: None,
            holds_devices: false,
        });
        spec
    }

    /// An OS rollout working on `node`: cordoned while it drains or updates.
    fn os_rollout_on(
        node: &str,
        phase: crate::os::rollout::OsNodePhase,
    ) -> crate::os::rollout::OsRollout {
        let mut rollout = crate::os::rollout::plan(
            "r1",
            "2026.42.0",
            "https://example/os-channel.json",
            "leader",
            vec![(
                node.into(),
                "10.0.0.2:9117".into(),
                false,
                "2026.41.0".into(),
            )],
            0,
        );
        rollout.nodes[0].phase = phase;
        rollout
    }

    /// #2120: an app that keeps its data in a host path stays on a node the
    /// OS rollout cordons, through the drain and the reboot, as a managed-
    /// volume app does. Moving it would start it away from its data.
    #[test]
    fn a_host_path_app_stays_on_its_node_through_an_os_rollout() {
        use crate::os::rollout::OsNodePhase;

        let (mut desired, mut cache) = stopped_and_applied_again(app_with_host_path(100));
        let app = AppId::new("db", "default");
        desired.scheduling.insert(app, placed_on(&["home"]));
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        desired.os_rollout = Some(os_rollout_on("home", OsNodePhase::Draining));
        desired.cordons.sync_reason(
            crate::cluster::cordon::CordonReason::OsRollout,
            &desired.os_rollout.as_ref().unwrap().cordoned_nodes(),
            "OS rollout r1",
        );
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert!(decisions.is_empty(), "draining: {decisions:?}");

        // Rebooting into the new version: out of gossip for a while.
        desired.os_rollout = Some(os_rollout_on("home", OsNodePhase::Updating));
        let alive = HashSet::from([NodeId::new("busy")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert!(decisions.is_empty(), "updating: {decisions:?}");
    }

    /// #3215: a node the OS rollout is updating takes no new work, even
    /// once it's back from its reboot with a fresh report and ready. The
    /// pass reads the cordon from the council's record, which holds the
    /// rollout's mark until the rollout marks the node done, not from the
    /// capacity view `relish nodes` read its label from.
    #[test]
    fn a_node_the_os_rollout_is_updating_takes_no_new_work_once_it_is_back() {
        use crate::os::rollout::OsNodePhase;

        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 2));
        desired.os_rollout = Some(os_rollout_on("home", OsNodePhase::Updating));
        desired.cordons.sync_reason(
            crate::cluster::cordon::CordonReason::OsRollout,
            &desired.os_rollout.as_ref().unwrap().cordoned_nodes(),
            "OS rollout r1",
        );
        let mut cache = ClusterStateCache::new();
        // Back, ready and emptier than the other node: fit alone would
        // pick it.
        cache.set_node(sched_node("home", 8000, BTreeMap::new()));
        cache.set_node(sched_node("busy", 4000, BTreeMap::new()));
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        let placed: Vec<&str> = decisions.iter().flat_map(nodes_of).collect();
        assert_eq!(placed, ["busy", "busy"], "{decisions:?}");
    }

    /// Outside an OS rollout a host-path app moves off a node that can't
    /// run it, as before: the path may be shared storage every node mounts.
    #[test]
    fn a_host_path_app_leaves_a_node_that_is_not_ready_outside_an_os_rollout() {
        let (mut desired, mut cache) = stopped_and_applied_again(app_with_host_path(100));
        let app = AppId::new("db", "default");
        desired.scheduling.insert(app, placed_on(&["home"]));
        let mut unready = sched_node("home", 4000, BTreeMap::new());
        unready.ready = false;
        cache.set_node(unready);
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["busy"]);
    }

    /// `node`, with room for more of everything in these tests, carrying
    /// `disk=<disk>`.
    fn disk_node(name: &str, disk: &str) -> SchedulerNodeState {
        sched_node(
            name,
            4000,
            BTreeMap::from([("disk".to_string(), disk.to_string())]),
        )
    }

    /// `db`, a volume app of `replicas` that requires `disk=ssd`, last placed
    /// on `homes`, over nodes `a` and `b` with an SSD and `c` and `d` with a
    /// spinning disk.
    fn ssd_app_on(
        homes: &[&str],
        replicas: u32,
    ) -> (DesiredState, ClusterStateCache, HashSet<NodeId>) {
        let db = AppId::new("db", "default");
        let mut spec = requiring_ssd(app_with_volume(100));
        spec.replicas = Replicas::Fixed(replicas);
        let mut desired = DesiredState::default();
        desired.apps.insert(db.clone(), spec);
        desired.last_placed_nodes.insert(
            db.clone(),
            (0..)
                .zip(homes.iter().map(|name| NodeId::new(*name)))
                .collect(),
        );
        desired.scheduling.insert(db, placed_on(homes));
        let mut cache = ClusterStateCache::new();
        for (name, disk) in [("a", "ssd"), ("b", "ssd"), ("c", "hdd"), ("d", "hdd")] {
            cache.set_node(disk_node(name, disk));
        }
        let alive = ["a", "b", "c", "d"].map(NodeId::new).into();
        (desired, cache, alive)
    }

    /// #3457: someone edits `placement.required` so the node holding the
    /// app's volume no longer matches. An app with no placement waits for
    /// that node, though another one matches: started there, it would have
    /// an empty volume.
    #[test]
    fn a_volume_app_whose_node_no_longer_matches_its_labels_waits_for_it() {
        let (mut desired, mut cache, alive) = ssd_app_on(&["c"], 1);
        desired
            .scheduling
            .insert(AppId::new("db", "default"), Vec::new());

        let plan = provenance_of(&mut cache, &desired, alive);

        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
        // Nor does it read as a cluster that can't run it: `relish wtf` says
        // which node it waits for.
        assert!(plan.unschedulable.is_empty(), "{:?}", plan.unschedulable);
    }

    /// The same edit on a running app (#3457): it keeps its placement.
    #[test]
    fn a_running_volume_app_stays_when_its_required_labels_change() {
        let (desired, mut cache, alive) = ssd_app_on(&["c"], 1);

        let plan = provenance_of(&mut cache, &desired, alive);

        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
    }

    /// Homes on different nodes, of which one still matches (#3457). Running,
    /// every replica stays. With no placement the whole app waits, as it does
    /// for a home that's away: placing only the replica whose home matches
    /// would record that node as the app's only home and forget the other.
    #[test]
    fn a_volume_app_keeps_every_home_when_only_some_match_its_labels() {
        for homes in [["a", "c"], ["c", "a"]] {
            let (mut desired, cache, alive) = ssd_app_on(&homes, 2);
            let plan = provenance_of(&mut cache.clone(), &desired, alive.clone());
            assert!(plan.decisions.is_empty(), "{homes:?}: {:?}", plan.decisions);

            desired
                .scheduling
                .insert(AppId::new("db", "default"), Vec::new());
            let plan = provenance_of(&mut cache.clone(), &desired, alive);
            assert!(plan.decisions.is_empty(), "{homes:?}: {:?}", plan.decisions);
        }
    }

    /// A scale-up beside a home that no longer matches (#3457): the replica
    /// there stays, and the new ordinals go only to nodes that match. With
    /// no matching node they stay unplaced, for want of the label.
    #[test]
    fn new_replicas_of_a_volume_app_go_only_to_matching_nodes() {
        let (desired, cache, alive) = ssd_app_on(&["c"], 3);
        let plan = provenance_of(&mut cache.clone(), &desired, alive);
        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        let mut placed = ordinals_of(&plan.decisions[0]);
        assert_eq!(placed.remove(0), (0, "c"));
        let mut added: Vec<&str> = placed.iter().map(|(_, node)| *node).collect();
        added.sort_unstable();
        assert_eq!(added, ["a", "b"]);

        let (desired, _, _) = ssd_app_on(&["c"], 2);
        let mut cache = ClusterStateCache::new();
        cache.set_node(disk_node("c", "hdd"));
        cache.set_node(disk_node("d", "hdd"));
        let alive = ["c", "d"].map(NodeId::new).into();
        let plan = provenance_of(&mut cache, &desired, alive);
        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
        let short = plan.unschedulable[&AppId::new("db", "default")];
        assert_eq!((short.placed, short.wanted), (1, 2));
        assert_eq!(
            short.reason,
            crate::meat::types::UnplacedReason::NoLabelMatch
        );
    }

    /// The autoscaler's count follows the same rule (#3457): scaled up, the
    /// replica at home stays; back at one, it's still the one kept.
    #[test]
    fn autoscaling_a_volume_app_keeps_a_home_that_no_longer_matches() {
        let db = AppId::new("db", "default");
        let (mut desired, cache, alive) = ssd_app_on(&["c"], 1);
        desired.autoscale_overrides = vec![(db.to_string(), 2)];
        let plan = provenance_of(&mut cache.clone(), &desired, alive.clone());
        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        assert_eq!(ordinals_of(&plan.decisions[0])[0], (0, "c"));

        desired
            .scheduling
            .insert(db.clone(), plan.decisions[0].placements.clone());
        desired.autoscale_overrides = vec![(db.to_string(), 1)];
        let plan = provenance_of(&mut cache.clone(), &desired, alive);
        assert_eq!(ordinals_of(&plan.decisions[0]), [(0, "c")]);
    }

    /// The forecast behind `relish apply --dry-run` runs the same pass
    /// (#3457): with `placement.required` edited, it says nothing new is
    /// placed, whether the app runs at its home or waits for it.
    #[test]
    fn a_forecast_leaves_a_volume_app_at_a_home_that_no_longer_matches() {
        let db = AppId::new("db", "default");
        let (mut desired, cache, alive) = ssd_app_on(&["c"], 1);
        let edited = desired.apps[&db].clone();
        let mut before = edited.clone();
        before.placement = None;
        desired.apps.insert(db.clone(), before);
        let members = PassMembers {
            alive,
            ..PassMembers::default()
        };
        let change = super::super::capacity::ForecastApp {
            app_id: db,
            spec: Some(edited),
            stopped: false,
        };

        for placed in [placed_on(&["c"]), Vec::new()] {
            desired.scheduling.insert(change.app_id.clone(), placed);
            let forecast = forecast_pass(
                cache.clone(),
                &desired,
                &members,
                false,
                std::slice::from_ref(&change),
            );
            assert_eq!(forecast[0].1, Default::default());
        }
    }

    /// A drain neither moves nor releases a volume app at a home that no
    /// longer matches (#3457), and a decommission still does release it.
    #[test]
    fn only_a_decommission_releases_a_home_that_no_longer_matches() {
        let (mut desired, cache, alive) = ssd_app_on(&["c"], 1);
        drain_node(&mut desired, "c", false);
        let plan = provenance_of(&mut cache.clone(), &desired, alive.clone());
        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);

        desired.drains.clear();
        desired.cordons = Default::default();
        decommission(&mut desired, "c");
        let plan = provenance_of(&mut cache.clone(), &desired, alive);
        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        assert_eq!(nodes_of(&plan.decisions[0]), ["a"]);
    }

    /// `relish move` is the way to a matching node (#3457): a target with the
    /// label is admitted from a home without it, one without is refused, and
    /// once the move has placed the replica on the target it stays there.
    #[test]
    fn a_move_takes_a_volume_app_from_a_home_that_no_longer_matches() {
        let db = AppId::new("db", "default");
        let (mut desired, cache, alive) = ssd_app_on(&["c"], 1);

        assert!(move_fit(cache.clone(), &desired, false, &db, &NodeId::new("a")).is_ok());
        let refused = move_fit(cache.clone(), &desired, false, &db, &NodeId::new("d"));
        let error = refused.unwrap_err().to_string();
        assert!(
            error.contains("lacks the required label disk=ssd"),
            "{error}"
        );

        desired.scheduling.insert(db.clone(), placed_on(&["a"]));
        desired
            .last_placed_nodes
            .insert(db, [(0, NodeId::new("a"))].into());
        let plan = provenance_of(&mut cache.clone(), &desired, alive);
        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
    }

    /// What the leader `busy` sees when `home` is a member it has only heard
    /// about: another node's gossip says `home` is alive, and no datagram of
    /// `home`'s own, which carries its labels, has arrived. The leader has
    /// `home`'s fresh report. That's a node back after gossip reaped it, and
    /// it's every node to a leader whose own Bun has just restarted (#3454).
    /// Both nodes carry `disk=ssd`.
    async fn home_is_back_before_its_labels() -> (
        Vec<MembershipSnapshot>,
        AggregatedState,
        crate::mustard::protocol::MustardNode<crate::mustard::transport::InMemoryTransport>,
    ) {
        use crate::mustard::message::{GossipMessage, GossipPayload, MembershipUpdate};

        let address = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let net = crate::mustard::transport::InMemoryNetwork::new();
        let mut leader = crate::mustard::protocol::MustardNode::new(
            NodeId::new("busy"),
            address(1),
            crate::mustard::config::GossipConfig::default(),
            net.register(address(1)).await,
        );
        leader.set_advertised_endpoints(9117, 9445, ssd());
        let relayed = GossipMessage::new(
            NodeId::new("relay"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("home"),
                    address: address(2),
                    state: NodeState::Alive,
                    incarnation: 7,
                }],
            },
        );
        assert!(leader.handle_message(address(3), relayed).await);

        let mut reports = AggregatedState::default();
        for name in ["busy", "home"] {
            let node = NodeId::new(name);
            reports.reports.insert(node.clone(), report(4000, 0));
            reports
                .readiness
                .insert(node.clone(), readiness(name, true));
            reports.capabilities.insert(
                node.clone(),
                crate::reporting::types::NodeCapabilityReport {
                    node_id: node.clone(),
                    capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
                    egress_enforcement: Vec::new(),
                    egress_degraded: false,
                    egress_affected_workloads: Vec::new(),
                },
            );
            reports
                .receive_deadlines
                .insert(node, tokio::time::Instant::now() + Duration::from_secs(30));
        }
        let members = leader.membership.snapshot();
        assert!(members.iter().any(|m| m.node_id.0 == "home"), "{members:?}");
        (members, reports, leader)
    }

    fn ssd() -> BTreeMap<String, String> {
        BTreeMap::from([("disk".to_string(), "ssd".to_string())])
    }

    /// `home`'s own first datagram, which says what labels it has.
    fn from_home(labels: BTreeMap<String, String>) -> crate::mustard::message::GossipMessage {
        use crate::mustard::message::{DirectoryExtension, GossipMessage, GossipPayload};

        let address = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let mut message = GossipMessage::new(
            NodeId::new("home"),
            7,
            GossipPayload::Ping { updates: vec![] },
        );
        message.extension = Some(DirectoryExtension {
            node_id: NodeId::new("home"),
            api_address: address(9127),
            reporting_address: address(9455),
            leader: None,
            leader_age_ms: 0,
            labels,
            disk_pressured: false,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            hmac: [0u8; 32],
        });
        message
    }

    fn requiring_ssd(mut spec: AppSpec) -> AppSpec {
        spec.placement = Some(toml::from_str(r#"required = ["disk=ssd"]"#).unwrap());
        spec
    }

    fn pass_over(
        members: &[MembershipSnapshot],
        reports: &AggregatedState,
        desired: &DesiredState,
    ) -> Vec<crate::meat::types::SchedulingDecision> {
        let alive = HashSet::from([NodeId::new("busy"), NodeId::new("home")]);
        plan_scheduling_pass(
            &mut build_cluster_cache(members, reports),
            desired,
            &alive,
            &mut QuotaLedger::default(),
        )
    }

    /// #3454: a volume app's node came back, and the leader's pass ran
    /// before the node's labels arrived. It took "not heard yet" for "no
    /// longer has the required label" and placed the app on the other
    /// labelled node, on a new, empty volume.
    #[tokio::test]
    async fn a_placed_volume_app_stays_while_its_nodes_labels_are_unheard() {
        let (members, reports, mut leader) = home_is_back_before_its_labels().await;
        let (mut desired, _) = stopped_and_applied_again(requiring_ssd(app_with_volume(100)));
        desired
            .scheduling
            .insert(AppId::new("db", "default"), placed_on(&["home"]));

        let decisions = pass_over(&members, &reports, &desired);
        assert!(decisions.is_empty(), "{decisions:?}");

        // Once the node has said it carries the label, nothing moves either.
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], 2));
        leader.handle_message(address, from_home(ssd())).await;
        let members = leader.membership.snapshot();
        let decisions = pass_over(&members, &reports, &desired);
        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// A council recovered from a backup leads with an empty member table, so
    /// every node's labels are unheard (#3454). The app stays on the home the
    /// recovery holds for it.
    #[tokio::test]
    async fn a_recovered_councils_volume_app_stays_while_labels_are_unheard() {
        let (members, reports, _) = home_is_back_before_its_labels().await;
        let (mut desired, _) = stopped_and_applied_again(requiring_ssd(app_with_volume(100)));
        let db = AppId::new("db", "default");
        desired.scheduling.insert(db.clone(), placed_on(&["home"]));
        desired.enter_recovery_epoch(0);

        let decisions = pass_over(&members, &reports, &desired);
        assert!(decisions.is_empty(), "{decisions:?}");
        assert!(desired.volume_holds.contains(&(db, NodeId::new("home"))));
    }

    /// The same gap for an app with no placement left (#3454): it waits,
    /// then goes back to its data.
    #[tokio::test]
    async fn a_returning_volume_app_waits_for_its_nodes_labels() {
        let (members, reports, mut leader) = home_is_back_before_its_labels().await;
        let (desired, _) = stopped_and_applied_again(requiring_ssd(app_with_volume(100)));

        let decisions = pass_over(&members, &reports, &desired);
        assert!(decisions.is_empty(), "{decisions:?}");

        let address = std::net::SocketAddr::from(([127, 0, 0, 1], 2));
        leader.handle_message(address, from_home(ssd())).await;
        let members = leader.membership.snapshot();
        let decisions = pass_over(&members, &reports, &desired);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["home"]);
    }

    /// A node that says it has no labels is heard, not unknown: an ordinary
    /// app that requires one leaves it.
    #[tokio::test]
    async fn a_node_that_says_it_has_no_labels_is_known_to_have_none() {
        let (members, reports) = home_is_back_without_its_label().await;
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(web.clone(), requiring_ssd(app_spec(100, 1)));
        desired.scheduling.insert(web, placed_on(&["home"]));
        let decisions = pass_over(&members, &reports, &desired);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["busy"]);
    }

    /// What the leader `busy` sees once `home` has restarted with `disk=ssd`
    /// taken out of its `[node] labels`, and has said so.
    async fn home_is_back_without_its_label() -> (Vec<MembershipSnapshot>, AggregatedState) {
        let (_, reports, mut leader) = home_is_back_before_its_labels().await;
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], 2));
        leader
            .handle_message(address, from_home(BTreeMap::new()))
            .await;
        (leader.membership.snapshot(), reports)
    }

    /// #3457: a node restarts without the label its volume app requires, and
    /// says so. The app keeps its placement there, and with none it waits;
    /// it used to start on `busy`, on a new, empty volume.
    #[tokio::test]
    async fn a_volume_app_keeps_a_home_that_restarted_without_its_label() {
        let (members, reports) = home_is_back_without_its_label().await;
        let (mut desired, _) = stopped_and_applied_again(requiring_ssd(app_with_volume(100)));
        let decisions = pass_over(&members, &reports, &desired);
        assert!(decisions.is_empty(), "with no placement: {decisions:?}");

        desired
            .scheduling
            .insert(AppId::new("db", "default"), placed_on(&["home"]));
        let decisions = pass_over(&members, &reports, &desired);
        assert!(decisions.is_empty(), "running: {decisions:?}");
    }

    /// What a pass decides for one app placed on `nodes`, while `home` is
    /// back and its labels are unheard.
    async fn pass_over_placed(
        spec: AppSpec,
        nodes: &[&str],
    ) -> Vec<crate::meat::SchedulingDecision> {
        let (members, reports, _) = home_is_back_before_its_labels().await;
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec);
        desired.scheduling.insert(app, placed_on(nodes));
        pass_over(&members, &reports, &desired)
    }

    /// An ordinary app keeps its replica on a node whose labels haven't been
    /// heard (#3454): stopping a healthy one for a late datagram helps
    /// nobody.
    #[tokio::test]
    async fn an_ordinary_app_stays_on_a_node_whose_labels_are_unheard() {
        let decisions = pass_over_placed(requiring_ssd(app_spec(100, 1)), &["home"]).await;
        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// The same for a daemon set's copy.
    #[tokio::test]
    async fn a_daemon_set_keeps_its_copy_on_a_node_whose_labels_are_unheard() {
        let mut daemon = requiring_ssd(app_spec(100, 1));
        daemon.replicas = Replicas::DaemonSet;
        let decisions = pass_over_placed(daemon, &["busy", "home"]).await;
        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// A volume app that requires no label takes no notice of unheard ones,
    /// placed or not (#3454).
    #[tokio::test]
    async fn a_volume_app_without_required_labels_never_waits_for_them() {
        let (members, reports, _) = home_is_back_before_its_labels().await;
        let (mut desired, _) = stopped_and_applied_again(app_with_volume(100));
        let db = AppId::new("db", "default");
        let decisions = pass_over(&members, &reports, &desired);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["home"]);

        desired.scheduling.insert(db, placed_on(&["home"]));
        let decisions = pass_over(&members, &reports, &desired);
        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// What a pass finds wrong with the homes of `db`, or `None` when it
    /// judged them and nothing was.
    fn problem_in(plan: &PassPlan) -> Option<HomeProblem> {
        plan.home_problems[&AppId::new("db", "default")].clone()
    }

    /// A pass over `db`, whose homes are `homes` by ordinal and whose first
    /// `placed` replicas still have their placement, after `change` to the
    /// node `home`. `other` and `busy` are well.
    fn pass_with_home(
        homes: &[&str],
        placed: usize,
        change: impl FnOnce(&mut SchedulerNodeState, &mut PassMembers),
    ) -> PassPlan {
        let db = AppId::new("db", "default");
        let mut spec = requiring_ssd(app_with_volume(100));
        spec.replicas = Replicas::Fixed(homes.len() as u32);
        let mut desired = DesiredState::default();
        desired.apps.insert(db.clone(), spec);
        let nodes = homes.iter().map(|name| NodeId::new(*name));
        desired
            .last_placed_nodes
            .insert(db.clone(), (0..).zip(nodes).collect());
        desired.scheduling.insert(db, placed_on(&homes[..placed]));
        let mut members = PassMembers {
            alive: ["home", "other", "busy"].map(NodeId::new).into(),
            ..PassMembers::default()
        };
        let mut home = disk_node("home", "ssd");
        change(&mut home, &mut members);
        let mut cache = ClusterStateCache::new();
        for node in [home, disk_node("other", "ssd"), disk_node("busy", "ssd")] {
            cache.set_node(node);
        }
        plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        )
    }

    type HomeChange = fn(&mut SchedulerNodeState, &mut PassMembers);

    /// One way to make the node `home` unable to take its replica back, for
    /// each of the seven reasons.
    const SEVEN: [(HomeProblemCode, HomeChange); 7] = [
        (HomeProblemCode::Away, |home, members| {
            members.alive.remove(&home.node_id);
        }),
        (HomeProblemCode::LabelsUnheard, |home, _| {
            home.labels = crate::meat::NodeLabels::Unheard;
        }),
        (HomeProblemCode::LabelsDiffer, |home, _| {
            home.labels = BTreeMap::new().into();
        }),
        (HomeProblemCode::Unreported, |home, members| {
            members.unheard.insert(home.node_id.clone());
        }),
        (HomeProblemCode::NotReady, |home, _| home.ready = false),
        (HomeProblemCode::Cordoned, |home, _| home.cordoned = true),
        (HomeProblemCode::NoRoom, |home, _| {
            home.allocated = home.allocatable;
        }),
    ];

    /// #3485: the pass keeps which of the seven reasons an app waits for, not
    /// only a line in the leader's log. It decides nothing, so there is
    /// nothing for it to commit.
    #[test]
    fn a_waiting_app_says_which_of_the_seven_reasons_applies() {
        for (code, change) in SEVEN {
            let plan = pass_with_home(&["home"], 0, change);
            let expected = HomeProblem::new(0, "home", code);
            assert_eq!(problem_in(&plan), Some(expected));
            assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
            let nothing = HashMap::new();
            assert!(quota_blocked_update(&nothing, &plan.quota_blocked).is_none());
            assert!(unschedulable_update(&HashMap::new(), &plan.unschedulable).is_none());
        }
        let well = pass_with_home(&["home"], 0, |_, _| {});
        assert_eq!(problem_in(&well), None);
        assert_eq!(well.decisions.len(), 1);
    }

    /// The same when another replica of the app keeps running (#3488).
    #[test]
    fn a_replica_waiting_beside_a_running_one_says_which_reason_applies() {
        for (code, change) in SEVEN {
            let plan = pass_with_home(&["other", "home"], 1, change);
            let expected = HomeProblem::new(1, "home", code);
            assert_eq!(problem_in(&plan), Some(expected));
            assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
        }
    }

    /// An app stays placed on a node that left the cluster, and the pass
    /// would skip it as settled; the node is still named. The other six
    /// don't stop a replica that's already there.
    #[test]
    fn a_placed_apps_home_is_a_problem_only_when_it_is_away() {
        for (code, change) in SEVEN {
            let found = problem_in(&pass_with_home(&["home"], 1, change));
            let expected =
                (code == HomeProblemCode::Away).then(|| HomeProblem::new(0, "home", code));
            assert_eq!(found, expected);
        }
        let suspected = pass_with_home(&["home"], 1, |home, members| {
            members.alive.remove(&home.node_id);
            members.suspect.insert(home.node_id.clone());
        });
        assert_eq!(problem_in(&suspected), None, "a suspicion may still clear");
    }

    /// With several homes in trouble the lowest ordinal is the one named,
    /// whether its replica is placed or waits, and the rest are counted, so
    /// every leader gives the same answer.
    #[test]
    fn the_lowest_ordinals_home_is_named_and_the_others_are_counted() {
        let both_wait = || pass_with_home(&["home", "gone"], 0, |home, _| home.cordoned = true);
        let expected = HomeProblem {
            more: 1,
            ..HomeProblem::new(0, "home", HomeProblemCode::Cordoned)
        };
        assert_eq!(problem_in(&both_wait()), Some(expected.clone()));
        assert_eq!(problem_in(&both_wait()), Some(expected), "a second leader");

        let placed_and_waiting = pass_with_home(&["gone", "home"], 1, |home, _| {
            home.ready = false;
        });
        assert_eq!(
            problem_in(&placed_and_waiting),
            Some(HomeProblem {
                more: 1,
                ..HomeProblem::new(0, "gone", HomeProblemCode::Away)
            })
        );
    }

    /// Judging the homes past the first that waits reserves nothing: the next
    /// app finds their room free.
    #[test]
    fn a_wait_leaves_no_room_reserved_on_the_apps_other_homes() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(disk_node("home", "ssd"));
        let before = cache.get_node(&NodeId::new("home")).unwrap().allocated;
        let db = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        let mut spec = app_with_volume(100);
        spec.replicas = Replicas::Fixed(2);
        desired.apps.insert(db.clone(), spec);
        desired.last_placed_nodes.insert(
            db,
            [(0, NodeId::new("home")), (1, NodeId::new("gone"))].into(),
        );
        let plan = provenance_of(&mut cache, &desired, [NodeId::new("home")].into());
        assert_eq!(problem_in(&plan).unwrap().node, "gone");
        let after = cache.get_node(&NodeId::new("home")).unwrap().allocated;
        assert_eq!(after, before);
    }

    /// An app its namespace's quota holds back is judged too, and a stopped
    /// one or one without a volume has nothing to judge.
    #[test]
    fn only_an_app_that_should_run_on_a_volume_is_judged() {
        let (mut desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let db = AppId::new("db", "default");
        desired
            .apps
            .insert(AppId::new("web", "default"), app_spec(100, 1));
        let alive = || HashSet::from([NodeId::new("busy")]);
        let plan = provenance_of(&mut cache, &desired, alive());
        assert_eq!(plan.home_problems.keys().collect::<Vec<_>>(), [&db]);

        desired.stopped_apps.insert(db);
        let plan = provenance_of(&mut cache, &desired, alive());
        assert!(plan.home_problems.is_empty(), "{:?}", plan.home_problems);
    }

    /// A new replica isn't placed on a node whose labels are unheard when
    /// it requires one, and is when it requires none.
    #[tokio::test]
    async fn a_new_app_avoids_a_node_with_unheard_labels_only_if_it_requires_one() {
        let (members, mut reports, _) = home_is_back_before_its_labels().await;
        // `busy` has no room, so `home` is the only choice.
        reports
            .reports
            .insert(NodeId::new("busy"), report(4000, 4000));
        for (spec, expected) in [(requiring_ssd(app_spec(100, 1)), 0), (app_spec(100, 1), 1)] {
            let mut desired = DesiredState::default();
            desired.apps.insert(AppId::new("web", "default"), spec);
            let placed: Vec<String> = pass_over(&members, &reports, &desired)
                .iter()
                .flat_map(|decision| &decision.placements)
                .map(|placement| placement.node_id.0.clone())
                .collect();
            assert_eq!(placed, vec!["home".to_string(); expected]);
        }
    }

    /// #211 made `relish stop` keep the spec; the app's ingress route must
    /// still go, or its host answers 503 instead of 404.
    #[test]
    fn a_stopped_app_has_no_cluster_ingress_route() {
        let mut desired = DesiredState::default();
        for name in ["kept", "stopped"] {
            let mut spec = app_spec(100, 1);
            spec.ingress = Some(toml::from_str(&format!("host = \"{name}.example\"")).unwrap());
            desired.apps.insert(AppId::new(name, "default"), spec);
        }
        desired
            .stopped_apps
            .insert(AppId::new("stopped", "default"));

        let hosts: Vec<_> = cluster_ingress(&desired)
            .into_iter()
            .map(|route| route.config.host)
            .collect();

        assert_eq!(hosts, ["kept.example"]);
    }

    /// Z6.7: stopping one laptop node moved all three frontends onto a single
    /// survivor, restarting the two that were serving fine.
    #[test]
    fn losing_a_node_replaces_only_its_replicas() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 3));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1);
        let nodes = nodes_of(&decisions[0]);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[..2], ["n1", "n2"], "survivors keep their replicas");
        assert!(["n1", "n2"].contains(&nodes[2]), "{nodes:?}");
    }

    /// A survivor's load outside this app, so the score ranks it apart.
    fn busier_node(name: &str, used_cpu: u64) -> SchedulerNodeState {
        let mut node = sched_node(name, 4000, BTreeMap::new());
        node.allocated = Resources::new(used_cpu, 0, 0);
        node
    }

    /// How many of a decision's placements land on each node.
    fn per_node(decision: &crate::meat::types::SchedulingDecision) -> BTreeMap<&str, usize> {
        let mut counts = BTreeMap::new();
        for node in nodes_of(decision) {
            *counts.entry(node).or_default() += 1;
        }
        counts
    }

    /// #346: a node running two of four replicas dies. Both survivors run
    /// the app and one is busier, so the bin-packer used to put both
    /// replacements there: three on one node, one on the other. Spreading
    /// (#2859) would put both on the emptier one for the same reason, were
    /// the replica count not the first sort key.
    #[test]
    fn replacements_spread_over_the_survivors_with_fewest_replicas() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 4));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n1", "n2", "n3"]));
        let mut cache = ClusterStateCache::new();
        cache.set_node(busier_node("n2", 2000));
        cache.set_node(sched_node("n3", 4000, BTreeMap::new()));
        // Both survivors report their replica.
        for name in ["n2", "n3"] {
            cache.reserve(&NodeId::new(name), &app, &Resources::new(100, 0, 0));
        }
        let alive = HashSet::from([NodeId::new("n2"), NodeId::new("n3")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        let nodes = nodes_of(&decisions[0]);
        let ordinals = ordinals_of(&decisions[0]);
        assert!(
            ordinals.contains(&(2, "n2")) && ordinals.contains(&(3, "n3")),
            "survivors keep their replicas: {ordinals:?}"
        );
        assert_eq!(
            per_node(&decisions[0]),
            BTreeMap::from([("n2", 2), ("n3", 2)]),
            "{nodes:?}"
        );
    }

    /// A one-replica app that states no CPU or memory request.
    fn request_less_app() -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = Replicas::Fixed(1);
        spec
    }

    /// #2859: request-less replicas already committed on `n1` count towards
    /// spread in the leader's pass, before any report lists them, so a new
    /// request-less app goes elsewhere.
    #[test]
    fn committed_request_less_placements_steer_a_new_app_away_in_the_pass() {
        let mut desired = DesiredState::default();
        for name in ["fleet0", "fleet1", "fleet2"] {
            let app = AppId::new(name, "default");
            desired.apps.insert(app.clone(), request_less_app());
            desired.scheduling.insert(
                app,
                vec![crate::meat::types::Placement {
                    node_id: NodeId::new("n1"),
                    resources: Resources::default(),
                    ordinal: 0,
                }],
            );
        }
        let db = AppId::new("db", "default");
        desired.apps.insert(db.clone(), request_less_app());
        let (mut cache, alive) = three_node_cache();

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        let placed: Vec<_> = decisions
            .iter()
            .filter(|d| d.app_id == db)
            .flat_map(nodes_of)
            .collect();
        assert_eq!(placed.len(), 1, "{decisions:?}");
        assert_ne!(placed[0], "n1", "{decisions:?}");
        assert!(
            decisions.iter().all(|d| d.app_id == db),
            "the committed fleet stays put: {decisions:?}"
        );
    }

    /// #2859: what a spreading pass placed, committed, is what the next pass
    /// keeps. Spread mustn't keep finding a slightly emptier node.
    #[test]
    fn a_spread_pass_is_stable_once_committed() {
        let mut desired = DesiredState::default();
        for i in 0..6 {
            desired.apps.insert(
                AppId::new(format!("fleet{i}"), "default"),
                request_less_app(),
            );
        }
        let (mut cache, alive) = three_node_cache();

        let first = plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        let mut per_node: BTreeMap<String, usize> = BTreeMap::new();
        for decision in &first {
            for node in nodes_of(decision) {
                *per_node.entry(node.to_string()).or_default() += 1;
            }
            desired
                .scheduling
                .insert(decision.app_id.clone(), decision.placements.clone());
        }
        assert_eq!(per_node.len(), 3, "{per_node:?}");

        let (mut cache, alive) = three_node_cache();
        let second =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert!(second.is_empty(), "{second:?}");
    }

    /// #346: the survivors' kept placements count towards spread even before
    /// their reports list the app (a new leader, or a report in transit).
    #[test]
    fn kept_placements_count_towards_spread_before_reports_list_them() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 4));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n2", "n3"]));
        let mut cache = ClusterStateCache::new();
        cache.set_node(busier_node("n2", 2000));
        cache.set_node(sched_node("n3", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n2"), NodeId::new("n3")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(
            per_node(&decisions[0]),
            BTreeMap::from([("n2", 2), ("n3", 2)]),
            "{:?}",
            nodes_of(&decisions[0])
        );
    }

    /// Spread gives way to resources: a survivor with no room left doesn't
    /// take a replacement, so the other one takes both.
    #[test]
    fn replacements_stack_only_when_the_other_survivor_is_full() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 4));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n1", "n2", "n3"]));
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        cache.set_node(busier_node("n3", 3950));
        let alive = HashSet::from([NodeId::new("n2"), NodeId::new("n3")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        // n2 and n3 keep ordinals 2 and 3; both replacements land on n2,
        // under the ordinals n1's replicas had.
        assert_eq!(
            ordinals_of(&decisions[0]),
            [(0, "n2"), (1, "n2"), (2, "n2"), (3, "n3")]
        );
    }

    /// #346: one of three nodes dies while gossip only suspects another
    /// survivor (a probe answered late on a loaded laptop). Suspicion isn't
    /// death: the suspect keeps its replica, the dead node's replica moves to
    /// a live survivor, and nothing else changes.
    #[test]
    fn a_suspect_node_keeps_its_replicas() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 3));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        // A suspect node isn't in the scheduler's cache: only live nodes are.
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1")]);
        let suspect = HashSet::from([NodeId::new("n2")]);

        let decisions = plan_scheduling_pass_with_dns(
            &mut cache,
            &desired,
            &alive,
            &suspect,
            &mut QuotaLedger::default(),
            false,
            &HashSet::new(),
        );

        assert_eq!(nodes_of(&decisions[0]), ["n1", "n2", "n1"]);

        // With every placement on a live or suspect node, nothing moves.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n1"]));
        let decisions = plan_scheduling_pass_with_dns(
            &mut cache,
            &desired,
            &alive,
            &suspect,
            &mut QuotaLedger::default(),
            false,
            &HashSet::new(),
        );
        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// A new leader that hasn't heard from a live node yet leaves that
    /// node's replicas alone.
    #[test]
    fn a_live_node_that_has_not_reported_yet_keeps_its_replicas() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 3));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(nodes_of(&decisions[0]), ["n1", "n2", "n1"]);

        // Reporting not ready is evidence; that node's replica moves.
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        let mut unready = sched_node("n2", 4000, BTreeMap::new());
        unready.ready = false;
        cache.set_node(unready);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(nodes_of(&decisions[0]), ["n1", "n1", "n1"]);
    }

    /// Z6.7: after node-3 (the leader) stopped, the new leader moved node-2's
    /// untouched frontend to node-1. It had node-2's state report but not yet
    /// its readiness and capability reports, so node-2 looked unready.
    #[test]
    fn a_node_whose_readiness_has_not_arrived_keeps_its_replicas() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 3));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2")]);
        let cache_with_n2_unready = || {
            let mut cache = ClusterStateCache::new();
            cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
            let mut n2 = sched_node("n2", 4000, BTreeMap::new());
            n2.ready = false;
            cache.set_node(n2);
            cache
        };

        let unheard = HashSet::from([NodeId::new("n2")]);
        let decisions = plan_scheduling_pass_with_dns(
            &mut cache_with_n2_unready(),
            &desired,
            &alive,
            &HashSet::new(),
            &mut QuotaLedger::default(),
            false,
            &unheard,
        );
        let nodes = nodes_of(&decisions[0]);
        assert_eq!(nodes[..2], ["n1", "n2"], "{nodes:?}");

        // Heard, and not ready: that's evidence, and the replica moves.
        let decisions = plan_scheduling_pass_with_dns(
            &mut cache_with_n2_unready(),
            &desired,
            &alive,
            &HashSet::new(),
            &mut QuotaLedger::default(),
            false,
            &HashSet::new(),
        );
        assert_eq!(nodes_of(&decisions[0]), ["n1", "n1", "n1"]);
    }

    #[test]
    fn only_fresh_nodes_missing_readiness_or_capability_evidence_are_unheard() {
        let alive: HashSet<NodeId> = [
            "complete",
            "no-readiness",
            "no-capability",
            "stale",
            "silent",
        ]
        .into_iter()
        .map(NodeId::new)
        .collect();
        let mut reports = AggregatedState::default();
        for name in ["complete", "no-readiness", "no-capability", "stale"] {
            reports.reports.insert(NodeId::new(name), report(4000, 0));
        }
        for name in ["complete", "no-capability"] {
            reports
                .readiness
                .insert(NodeId::new(name), readiness(name, true));
        }
        for name in ["complete", "no-readiness"] {
            reports.capabilities.insert(
                NodeId::new(name),
                crate::reporting::types::NodeCapabilityReport {
                    node_id: NodeId::new(name),
                    capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
                    egress_enforcement: Vec::new(),
                    egress_degraded: false,
                    egress_affected_workloads: Vec::new(),
                },
            );
        }
        reports.stale_nodes.insert(NodeId::new("stale"));

        let unheard = unheard_nodes(&alive, &reports, Duration::from_secs(300));

        assert_eq!(
            unheard,
            HashSet::from([NodeId::new("no-readiness"), NodeId::new("no-capability")]),
            "a stale node lost its evidence; a silent one isn't in the cache at all"
        );
    }

    /// Readiness evidence from a Bun that is still coming up: `agent` is
    /// running, `api` has been in its first start for `starting_for_ms`,
    /// after `restarts` earlier attempts.
    fn starting_readiness(
        name: &str,
        starting_for_ms: u64,
        restarts: u32,
    ) -> crate::reporting::types::NodeReadinessReport {
        use crate::bun::readiness::{SubsystemEvidence, SubsystemState};
        let observed_at_unix_ms = 1_800_000_000_000;
        let subsystem = |name: &str, state| SubsystemEvidence {
            name: name.to_string(),
            critical: true,
            state,
            state_since_unix_ms: observed_at_unix_ms - starting_for_ms,
            last_error: None,
            last_error_unix_ms: None,
            restart_count: 0,
        };
        let mut api = subsystem("api", SubsystemState::Starting);
        api.restart_count = restarts;
        crate::reporting::types::NodeReadinessReport {
            node_id: NodeId::new(name),
            evidence: crate::bun::readiness::NodeReadinessEvidence {
                ready: false,
                observed_at_unix_ms,
                subsystems: vec![subsystem("agent", SubsystemState::Ready), api],
            },
        }
    }

    /// Fresh reports from `n1`, `n2` and `n3`, each with a capability
    /// report; `n3`'s readiness is `n3_readiness`, the others are ready.
    fn reports_with_n3_readiness(
        n3_readiness: crate::reporting::types::NodeReadinessReport,
    ) -> (Vec<MembershipSnapshot>, AggregatedState) {
        let members = vec![member("n1", 1), member("n2", 2), member("n3", 3)];
        let mut reports = AggregatedState::default();
        for name in ["n1", "n2", "n3"] {
            reports.reports.insert(NodeId::new(name), report(4000, 0));
            reports.capabilities.insert(
                NodeId::new(name),
                crate::reporting::types::NodeCapabilityReport {
                    node_id: NodeId::new(name),
                    capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
                    egress_enforcement: Vec::new(),
                    egress_degraded: false,
                    egress_affected_workloads: Vec::new(),
                },
            );
            reports.receive_deadlines.insert(
                NodeId::new(name),
                tokio::time::Instant::now() + Duration::from_secs(30),
            );
        }
        for name in ["n1", "n2"] {
            reports
                .readiness
                .insert(NodeId::new(name), readiness(name, true));
        }
        reports.readiness.insert(NodeId::new("n3"), n3_readiness);
        (members, reports)
    }

    /// #1449: a Bun that restarts (a crash, `systemctl restart`, an upgrade
    /// exec) adopts its running replicas, and its first report goes out
    /// while its API, DNS, ingress and registry are still starting, so it
    /// says "not ready". The leader took that as evidence and moved the
    /// node's replica, and the node then retired the replica it had just
    /// adopted. A node still in its first start hasn't failed anything: it
    /// keeps what it runs, and gets nothing new until it is ready.
    #[test]
    fn a_restarting_node_keeps_its_replicas_while_its_subsystems_start() {
        let app = AppId::new("hello", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 3));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        let (members, reports) = reports_with_n3_readiness(starting_readiness("n3", 500, 0));
        let alive: HashSet<NodeId> = members.iter().map(|m| m.node_id.clone()).collect();
        let mut cache = build_cluster_cache(&members, &reports);
        let unheard = unheard_nodes(&alive, &reports, Duration::from_secs(300));

        let decisions = plan_scheduling_pass_with_dns(
            &mut cache,
            &desired,
            &alive,
            &HashSet::new(),
            &mut QuotaLedger::default(),
            false,
            &unheard,
        );

        assert!(decisions.is_empty(), "{decisions:?}");
        assert!(
            !cache.get_node(&NodeId::new("n3")).unwrap().ready,
            "nothing new lands on a node that is still starting"
        );
    }

    /// Starting is only a reprieve while it is a first start, and only for
    /// the stale-node grace. A subsystem being rebuilt after a failure, one
    /// that hasn't come up within the grace, or a degraded one is evidence:
    /// those nodes' replicas move.
    #[test]
    fn only_a_first_start_within_the_grace_counts_as_unheard() {
        let grace = Duration::from_secs(300);
        let cases = [
            (
                "first start, just begun",
                starting_readiness("n3", 500, 0),
                true,
            ),
            (
                "first start, past the grace",
                starting_readiness("n3", 300_000, 0),
                false,
            ),
            (
                "rebuilt after a failure",
                starting_readiness("n3", 500, 1),
                false,
            ),
            ("degraded", readiness("n3", false), false),
        ];
        for (case, evidence, kept) in cases {
            let (members, reports) = reports_with_n3_readiness(evidence);
            let alive: HashSet<NodeId> = members.iter().map(|m| m.node_id.clone()).collect();
            let unheard = unheard_nodes(&alive, &reports, grace);
            assert_eq!(unheard.contains(&NodeId::new("n3")), kept, "{case}");
            assert!(!unheard.contains(&NodeId::new("n1")), "{case}");
        }
    }

    #[test]
    fn scaling_down_keeps_the_first_placements() {
        let app = AppId::new("frontend", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 2));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        let mut cache = ClusterStateCache::new();
        for name in ["n1", "n2", "n3"] {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2"), NodeId::new("n3")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(nodes_of(&decisions[0]), ["n1", "n2"]);
    }

    #[test]
    fn decommissioned_node_is_not_scheduled_from_stale_reports() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("old-worker", 4000, BTreeMap::new()));
        cache.set_node(sched_node("replacement", 4000, BTreeMap::new()));
        let mut desired = DesiredState::default();
        desired.security_state.crl.retired_nodes.insert(
            "old-worker".into(),
            crate::cluster::retirement::NodeRetirement {
                node_id: "old-worker".into(),
                retired_by: "operator".into(),
                reason: "powered off".into(),
                retired_at_unix_ms: 30,
                released_placements: Default::default(),
                released_registry_writers: Default::default(),
                released_node_fault: None,
                released_endpoint_consumer: false,
                held_copies_lost: Vec::new(),
            },
        );
        let app = AppId::new("web", "default");
        let mut spec = app_spec(100, 1);
        spec.replicas = Replicas::DaemonSet;
        desired.apps.insert(app, spec);
        let alive = HashSet::from([NodeId::new("old-worker"), NodeId::new("replacement")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].placements.len(), 1);
        assert_eq!(
            decisions[0].placements[0].node_id,
            NodeId::new("replacement")
        );
    }

    #[test]
    fn cordoned_node_receives_no_placement() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("up", 4000, BTreeMap::new()));

        let mut desired = DesiredState::default();
        let a = AppId::new("a", "prod");
        desired.apps.insert(a.clone(), app_spec(100, 1));
        desired.cordons.set(
            "up",
            crate::cluster::cordon::CordonReason::Upgrade,
            "upgrade up-1",
            1,
        );
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);

        let alive = HashSet::from([NodeId::new("up")]);
        let mut quotas = QuotaLedger::default();
        let decisions = plan_scheduling_pass(&mut cache, &desired, &alive, &mut quotas);
        assert!(
            decisions.is_empty(),
            "a cordoned node must not receive placements: {decisions:?}"
        );
    }

    /// A pass planned from the cordon record, as the leader's loop plans it.
    fn plan_with_cordons(
        cache: &mut ClusterStateCache,
        desired: &DesiredState,
        alive: &[&str],
    ) -> Vec<crate::meat::types::SchedulingDecision> {
        crate::meat::filter::apply_cordons(cache, &desired.cordons);
        let alive: HashSet<NodeId> = alive.iter().map(|name| NodeId::new(*name)).collect();
        plan_scheduling_pass(cache, desired, &alive, &mut QuotaLedger::default())
    }

    /// #2106: a cordon keeps new work off a node, not the work it runs. A
    /// replica already there stays, for every reason that doesn't move
    /// work; the OS rollout's moves it, as its reboot needs, and so does the
    /// node-drain fault's.
    #[test]
    fn a_cordon_keeps_what_the_node_runs_unless_its_reason_moves_work() {
        use crate::cluster::cordon::CordonReason;

        for reason in CordonReason::ALL {
            let mut cache = ClusterStateCache::new();
            cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
            cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
            let mut desired = DesiredState::default();
            let app = AppId::new("web", "default");
            desired.apps.insert(app.clone(), app_spec(100, 1));
            desired.scheduling.insert(app, placed_on(&["n1"]));
            desired.cordons.set("n1", reason, "someone", 1);

            let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2"]);

            if reason.moves_work() {
                assert_eq!(decisions.len(), 1, "{reason}: {decisions:?}");
                assert_eq!(nodes_of(&decisions[0]), ["n2"], "{reason}");
            } else {
                assert!(decisions.is_empty(), "{reason} moved work: {decisions:?}");
            }
        }
    }

    /// #2106: a node-drain fault withdraws its node's readiness on the node
    /// itself, so the node reports not ready while the fault's mark holds
    /// it. Its replicas move at once, as the fault means them to, and the
    /// cordon says so too (`moves_work`), so the record and what happens
    /// agree.
    #[test]
    fn a_node_drain_fault_moves_what_its_unready_node_runs() {
        use crate::cluster::cordon::CordonReason;

        assert!(CordonReason::Fault.moves_work());
        let mut cache = ClusterStateCache::new();
        let mut faulted = sched_node("n1", 4000, BTreeMap::new());
        faulted.ready = false; // the node's own `node:chaos-drain` check
        cache.set_node(faulted);
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let mut desired = DesiredState::default();
        let app = AppId::new("web", "default");
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app, placed_on(&["n1"]));
        desired
            .cordons
            .set("n1", CordonReason::Fault, "node-drain fault 1", 1);

        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2"]);

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["n2"]);
    }

    /// A scale-up keeps the replica on the cordoned node and puts the new
    /// one elsewhere.
    #[test]
    fn a_scale_up_places_nothing_new_on_a_cordoned_node() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let mut desired = DesiredState::default();
        let app = AppId::new("web", "default");
        desired.apps.insert(app.clone(), app_spec(100, 3));
        desired.scheduling.insert(app, placed_on(&["n1"]));
        desired.cordons.set(
            "n1",
            crate::cluster::cordon::CordonReason::Operator,
            "alice",
            1,
        );

        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2"]);

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["n1", "n2", "n2"]);
    }

    /// A daemon set's copy on a cordoned node stays; a cordoned node that
    /// has none gets none.
    #[test]
    fn a_daemon_stays_on_a_cordoned_node_and_none_is_added_to_one() {
        let mut desired = DesiredState::default();
        let app = AppId::new("mon", "system");
        let mut spec = app_spec(100, 1);
        spec.replicas = Replicas::DaemonSet;
        desired.apps.insert(app.clone(), spec);
        desired.scheduling.insert(app, placed_on(&["n1"]));
        desired.cordons.set(
            "n1",
            crate::cluster::cordon::CordonReason::Operator,
            "alice",
            1,
        );
        desired.cordons.set(
            "n2",
            crate::cluster::cordon::CordonReason::Fault,
            "node-drain fault 1",
            1,
        );

        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2"]);
        assert!(decisions.is_empty(), "{decisions:?}");

        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n3", 4000, BTreeMap::new()));
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        let mut nodes = nodes_of(&decisions[0]);
        nodes.sort();
        assert_eq!(nodes, ["n1", "n3"]);
    }

    /// A volume app started again waits for its home while an operator
    /// holds it cordoned: starting it there is new work, and starting it
    /// anywhere else would start it on an empty volume.
    #[test]
    fn a_volume_app_waits_while_its_home_is_cordoned() {
        let (mut desired, mut cache) = stopped_and_applied_again(app_with_volume(100));
        desired.cordons.set(
            "home",
            crate::cluster::cordon::CordonReason::Operator,
            "alice",
            1,
        );

        let decisions = plan_with_cordons(&mut cache, &desired, &["busy", "home"]);
        assert!(decisions.is_empty(), "{decisions:?}");

        desired
            .cordons
            .clear("home", crate::cluster::cordon::CordonReason::Operator);
        let (_, mut cache) = stopped_and_applied_again(app_with_volume(100));
        let decisions = plan_with_cordons(&mut cache, &desired, &["busy", "home"]);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(nodes_of(&decisions[0]), ["home"]);
    }

    /// #2106: a new leader seeds what it has seen without an event, then
    /// records one event per mark set or cleared.
    #[tokio::test]
    async fn the_leader_records_a_timeline_event_per_cordon_change() {
        use crate::bun::events::{EventKind, EventStore};
        use crate::cluster::cordon::{CordonReason, Cordons};

        let mut seen = None;
        let mut record = Cordons::default();
        record.set("n1", CordonReason::Upgrade, "upgrade up-1", 1);
        assert!(
            cordon_changes_since(&mut seen, &record).is_empty(),
            "seeding"
        );

        record.set("n1", CordonReason::Operator, "alice", 1);
        let changes = cordon_changes_since(&mut seen, &record);
        assert_eq!(changes.len(), 1);
        assert!(
            cordon_changes_since(&mut seen, &record).is_empty(),
            "no change"
        );

        record.clear("n1", CordonReason::Upgrade);
        let mut changes = changes;
        changes.extend(cordon_changes_since(&mut seen, &record));
        record.clear("n1", CordonReason::Operator);
        changes.extend(cordon_changes_since(&mut seen, &record));
        assert_eq!(changes.len(), 3);

        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        record_cordon_events(&changes, Some(&events)).await;
        let store = events.read().await;
        let recorded = store.recent(10, None, None);
        assert_eq!(recorded.len(), 3);
        assert!(recorded.iter().all(|event| event.kind == EventKind::Cordon
            && event.node.as_deref() == Some("n1")));
        let messages: Vec<&str> = recorded
            .iter()
            .map(|event| event.message.as_str())
            .collect();
        assert_eq!(
            messages,
            [
                "n1 cordoned by an operator (set by alice): it takes no new work",
                "n1: the bun upgrade's cordon cleared (set by upgrade up-1); \
                 still cordoned for another reason",
                "n1 uncordoned: an operator's cordon cleared (set by alice), the last it held",
            ]
        );
        assert_eq!(recorded[0].details["reason"], "operator");
        assert_eq!(recorded[0].details["change"], "set");
        assert_eq!(recorded[2].details["still_cordoned"], "false");
    }

    /// #659: the decisions of a drain's move. The pass that places the
    /// replacement says which replica it replaces and which nodes were
    /// left out as cordoned; the pass that stops the old replica records
    /// the move, which until now left nothing in the timeline.
    #[test]
    fn a_drains_move_records_the_replacement_and_then_the_stop() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["n1"]));
        drain_node(&mut desired, "n1", false);
        desired.cordons.set(
            "n3",
            crate::cluster::cordon::CordonReason::Upgrade,
            "upgrade up-1",
            1,
        );
        desired.cordons.set(
            "n3",
            crate::cluster::cordon::CordonReason::Operator,
            "bob",
            1,
        );
        let alive = || HashSet::from(["n1", "n2", "n3"].map(NodeId::new));
        let fresh = |desired: &DesiredState, serving: &[(&str, u32)]| {
            let mut cache = three_nodes();
            crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
            for (node, ordinal) in serving {
                cache.record_serving_instance(&NodeId::new(*node), &app, *ordinal);
            }
            cache
        };

        let plan = provenance_of(&mut fresh(&desired, &[("n1", 0)]), &desired, alive());
        assert!(plan.drain_moves.is_empty(), "nothing has stopped yet");
        let placed = plan.provenance[&app].clone().into_details();
        assert_eq!(placed["rule"], "placement.scored");
        assert_eq!(placed["leaving"], "default__web-0 on n1");
        assert_eq!(placed["cordoned"], "n1 (drain), n3 (operator, upgrade)");
        assert!(
            placed["default__web-1"].starts_with("n2:"),
            "the only node that isn't cordoned: {placed:?}"
        );

        // Committed, and the replacement serves: the old replica stops.
        desired
            .scheduling
            .insert(app.clone(), plan.decisions[0].placements.clone());
        // The leader commits the drain's step for it first (#3098): a pass
        // stops only a leaving replica that holds one.
        let mut cache = fresh(&desired, &[("n1", 0), ("n2", 1)]);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        let plan = provenance_of(&mut cache, &desired, alive());
        assert_eq!(placed_pairs(&plan.decisions, &app), [("n2".to_string(), 1)]);
        assert!(plan.provenance.is_empty(), "nothing new was placed");
        let moved = plan.drain_moves[&app].clone().into_details();
        assert_eq!(
            moved,
            BTreeMap::from([
                ("rule".to_string(), "placement.drain_moved".to_string()),
                ("draining".to_string(), "n1".to_string()),
                ("stopped".to_string(), "default__web-0 on n1".to_string()),
                ("wanted".to_string(), "1".to_string()),
            ])
        );
        let events = drain_move_events(plan.drain_moves);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].app_id, app);
        assert_eq!(events[0].severity, crate::bun::events::EventSeverity::Info);
        assert_eq!(
            events[0].message,
            "moved default/web off n1, which is draining: stopped default__web-0 there, which \
             the app can spare"
        );
    }

    /// `relish stop` on an app with a replica on a draining node stops it.
    /// That isn't a move, and isn't recorded as one.
    #[test]
    fn a_stopped_apps_replica_leaving_a_draining_node_is_not_a_move() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["n1"]));
        desired.stopped_apps.insert(app.clone());
        drain_node(&mut desired, "n1", false);
        let mut cache = three_nodes();
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        let plan = provenance_of(
            &mut cache,
            &desired,
            HashSet::from(["n1", "n2", "n3"].map(NodeId::new)),
        );
        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        assert!(plan.drain_moves.is_empty(), "{:?}", plan.drain_moves);
    }

    /// An app that's short says which cordoned nodes could have run it, so
    /// "no room" on a cluster with a drained node explains itself.
    #[test]
    fn a_short_app_names_the_cordoned_nodes_that_could_have_run_it() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(3000, 2));
        drain_node(&mut desired, "n1", false);
        let alive = HashSet::from(["n1", "n2"].map(NodeId::new));
        let fresh = |desired: &DesiredState| {
            let mut cache = ClusterStateCache::new();
            for name in ["n1", "n2"] {
                cache.set_node(sched_node(name, 4000, BTreeMap::new()));
            }
            crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
            cache
        };
        // One replica fits on n2; the other would have fitted on n1.
        let plan = provenance_of(&mut fresh(&desired), &desired, alive.clone());
        let short = plan.unschedulable[&app];
        assert_eq!(plan.cordoned_out[&app], "n1 (drain)");
        let events = shortfall_events(
            &[ShortfallChange::Started(app.clone(), short)],
            &desired,
            &alive,
            &plan.cordoned_out,
        );
        assert_eq!(events[0].details["rule"], "placement.short");
        assert_eq!(events[0].details["cordoned"], "n1 (drain)");

        // With no node cordoned, the key is absent.
        desired.cordons = Default::default();
        desired.drains.clear();
        desired.apps.insert(app.clone(), app_spec(3000, 3));
        let plan = provenance_of(&mut fresh(&desired), &desired, alive.clone());
        assert!(plan.cordoned_out.is_empty());
        let events = shortfall_events(
            &[ShortfallChange::Started(
                app.clone(),
                plan.unschedulable[&app],
            )],
            &desired,
            &alive,
            &plan.cordoned_out,
        );
        assert!(!events[0].details.contains_key("cordoned"));
    }

    /// #3004: evidence costs room in the events ring, so a decision names
    /// only the cordoned nodes that changed what the scheduler could
    /// choose. A cordoned node the app couldn't have run on anyway (no
    /// room, the wrong labels) is no part of why it went where it did.
    #[test]
    fn a_cordoned_node_that_could_not_run_the_app_is_not_evidence() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(3000, 1));
        desired.cordons.set(
            "n1",
            crate::cluster::cordon::CordonReason::Operator,
            "alice",
            1,
        );
        let mut cache = ClusterStateCache::new();
        // n1 is cordoned and too small for the app; n2 takes it.
        cache.set_node(sched_node("n1", 1000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        let plan = provenance_of(
            &mut cache,
            &desired,
            HashSet::from(["n1", "n2"].map(NodeId::new)),
        );
        let placed = plan.provenance[&app].clone().into_details();
        assert_eq!(placed["rule"], "placement.scored");
        assert!(!placed.contains_key("cordoned"), "{placed:?}");
    }

    /// #3004: a rollout that cordons half a big cluster mustn't put every
    /// node's name on every placement. The list names four and counts the
    /// rest.
    #[test]
    fn the_cordoned_evidence_names_four_nodes_and_counts_the_rest() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        let mut cache = ClusterStateCache::new();
        let names: Vec<String> = (1..=8).map(|index| format!("n{index}")).collect();
        for name in &names {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        for name in &names[..7] {
            desired.cordons.set(
                name,
                crate::cluster::cordon::CordonReason::Operator,
                "alice",
                1,
            );
        }
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        let alive: HashSet<NodeId> = names.iter().map(NodeId::new).collect();
        let plan = provenance_of(&mut cache, &desired, alive);
        let placed = plan.provenance[&app].clone().into_details();
        assert_eq!(
            placed["cordoned"],
            "n1 (operator), n2 (operator), n3 (operator), n4 (operator) and 3 more"
        );
    }

    /// The move's sentence has to be true of a replica that wasn't serving
    /// too: the pass stops such a replica whether or not the app has the
    /// replicas it needs, because it adds nothing to them.
    #[test]
    fn a_drains_move_of_a_replica_that_was_not_serving_says_nothing_untrue() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        // Surged already: the old replica on n1, its replacement on n2.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2"]));
        drain_node(&mut desired, "n1", false);
        // n1 reports its replica not serving; the replacement isn't yet
        // either, so the app has nothing serving at all.
        let mut cache = three_nodes();
        crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
        // It costs the app nothing, so the leader gives it its step (#3098).
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        let plan = provenance_of(
            &mut cache,
            &desired,
            HashSet::from(["n1", "n2", "n3"].map(NodeId::new)),
        );
        assert_eq!(placed_pairs(&plan.decisions, &app), [("n2".to_string(), 1)]);
        let events = drain_move_events(plan.drain_moves);
        assert_eq!(
            events[0].message,
            "moved default/web off n1, which is draining: stopped default__web-0 there, which \
             the app can spare"
        );
    }

    /// L3 of the review of #3169: the sentence is written from the
    /// placements, not from the decision's evidence, which is cut at 200
    /// bytes. With many replicas it used to end in half a name and never
    /// said how many stopped.
    #[test]
    fn a_drains_move_of_many_replicas_counts_them_and_names_twelve() {
        let app = AppId::new("web", "default");
        let spec = app_spec(100, 300);
        let on_n1: Vec<(&str, u32)> = (0..300).map(|ordinal| ("n1", ordinal)).collect();
        let leaving = placed_as(&spec, &on_n1);
        let moved = drain_move_provenance(&app, 300, &leaving, &[]).expect("a move");
        let details = moved.clone().into_details();
        assert!(details["stopped"].ends_with('…'), "{}", details["stopped"]);
        let events = drain_move_events(BTreeMap::from([(app.clone(), moved)]));
        assert_eq!(
            events[0].message,
            "moved default/web off n1, which is draining: stopped 300 replicas there \
             (default__web-0, default__web-1, default__web-2, default__web-3, default__web-4, \
             default__web-5, default__web-6, default__web-7, default__web-8, default__web-9, \
             default__web-10, default__web-11, +288 more), which the app can spare"
        );

        // Twelve are all named, in the sentence a small move has always had.
        let moved = drain_move_provenance(&app, 300, &leaving[..12], &[]).expect("a move");
        let events = drain_move_events(BTreeMap::from([(app, moved)]));
        assert_eq!(
            events[0].message,
            "moved default/web off n1, which is draining: stopped default__web-0, \
             default__web-1, default__web-2, default__web-3, default__web-4, default__web-5, \
             default__web-6, default__web-7, default__web-8, default__web-9, default__web-10, \
             default__web-11 there, which the app can spare"
        );
    }

    /// T1 of #3131's review: "drained" follows the node's job chunks as the
    /// leader's task sync counts them. A count the leader can't vouch for is
    /// never read as zero, a run still running chunks is named in what's
    /// left, and once the node runs none it's drained, said once.
    #[tokio::test]
    async fn a_drained_node_waits_for_its_job_chunks_and_an_unknown_count_is_not_zero() {
        use crate::bun::events::EventStore;
        use crate::cluster::drain::NodeActivity;

        let mut desired = DesiredState::default();
        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        let mut observer = crate::cluster::drain_events::DrainObserver::default();
        record_drain_changes(&mut observer, &desired, &BTreeMap::new(), 1, Some(&events)).await;
        drain_node(&mut desired, "n1", false);
        let changes = |recorded: &[crate::bun::events::ClusterEvent]| -> Vec<String> {
            recorded
                .iter()
                .map(|event| event.details["change"].clone())
                .collect()
        };

        // The leader has no answer from n1's task sync: it can't say.
        let unknown = BTreeMap::from([("n1".to_string(), None)]);
        for now in [2, 3] {
            record_drain_changes(&mut observer, &desired, &unknown, now, Some(&events)).await;
        }
        let recorded = events.read().await.recent(10, None, None);
        assert_eq!(changes(&recorded), ["started"], "unknown isn't drained");

        // n1 answers: run 12 still runs three chunks there. The timeout
        // passes (the drain started at 0 with 600 s).
        let running = BTreeMap::from([(
            "n1".to_string(),
            Some(NodeActivity {
                replicas: Vec::new(),
                job_chunks: BTreeMap::from([(12, 3)]),
            }),
        )]);
        record_drain_changes(&mut observer, &desired, &running, 601, Some(&events)).await;
        let recorded = events.read().await.recent(10, None, None);
        assert_eq!(changes(&recorded), ["started", "timed_out"]);
        assert_eq!(
            recorded[1].message,
            "drain of n1 timed out after 10m with 3 chunks of run 12 still running: the node \
             stays cordoned, the moves carry on and nothing blocked was stopped"
        );
        assert_eq!(recorded[1].details["job_chunks_running"], "12 (3 chunks)");

        // The chunks finish: drained, once.
        let idle = BTreeMap::from([("n1".to_string(), Some(NodeActivity::default()))]);
        for now in [700, 701] {
            record_drain_changes(&mut observer, &desired, &idle, now, Some(&events)).await;
        }
        let recorded = events.read().await.recent(10, None, None);
        assert_eq!(changes(&recorded), ["started", "timed_out", "drained"]);
    }

    /// #659 with #3098: what "drained" in the timeline waits for, and what
    /// it doesn't. It waits for the node to report the moved replica gone.
    /// It doesn't wait for the app's budget step: a step that spends 1 of
    /// `max_unavailable` is held until the replacement serves, which can be
    /// long after the node is empty. The node is drained all the same, and
    /// says so once; the step's release says nothing more.
    #[tokio::test]
    async fn drained_follows_the_node_and_not_the_budget_step_a_slow_replacement_still_holds() {
        use crate::bun::events::EventStore;
        use crate::cluster::drain::{DrainWorkload, NodeActivity};

        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        let mut spec = app_spec(100, 2);
        spec.deploy = Some(toml::from_str("max_unavailable = 1\n").unwrap());
        desired.apps.insert(app.clone(), spec);
        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        let mut observer = crate::cluster::drain_events::DrainObserver::default();
        record_drain_changes(&mut observer, &desired, &BTreeMap::new(), 1, Some(&events)).await;
        // n1 and n2 run it; n1 drains, and its replacement is placed on n3.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        drain_node(&mut desired, "n1", false);
        let runs = |replicas: &[u32]| {
            let replicas = replicas
                .iter()
                .map(|ordinal| DrainWorkload {
                    app: app.clone(),
                    ordinal: *ordinal,
                })
                .collect();
            let activity = NodeActivity {
                replicas,
                job_chunks: BTreeMap::new(),
            };
            BTreeMap::from([("n1".to_string(), Some(activity))])
        };
        let changes = |recorded: &[crate::bun::events::ClusterEvent]| -> Vec<String> {
            recorded
                .iter()
                .filter(|event| event.kind == crate::bun::events::EventKind::Drain)
                .map(|event| event.details["change"].clone())
                .collect()
        };
        let steps = |desired: &DesiredState| {
            desired
                .rollouts
                .get(&app)
                .map_or(0, |rollouts| rollouts.relocating.len())
        };
        // The replacement on n3 doesn't serve yet. The app may be one
        // short, so n1's replica gets a step that spends the budget.
        let slow = || {
            let mut cache = three_nodes();
            cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
            cache.record_serving_instance(&NodeId::new("n2"), &app, 1);
            cache
        };
        record_drain_changes(&mut observer, &desired, &runs(&[0]), 2, Some(&events)).await;
        let mut cache = slow();
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        assert_eq!(desired.rollouts[&app].relocating[0].unavailable, 1);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        desired
            .scheduling
            .insert(app.clone(), decisions[0].placements.clone());
        assert_eq!(
            placed_pairs(&decisions, &app),
            [("n2".to_string(), 1), ("n3".to_string(), 2)]
        );

        // n1 is still stopping it: not drained.
        record_drain_changes(&mut observer, &desired, &runs(&[0]), 3, Some(&events)).await;
        assert_eq!(
            changes(&events.read().await.recent(10, None, None)),
            ["started"]
        );

        // n1 reports it gone, and n3 still doesn't serve. The step is held,
        // and the node is drained.
        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new("n2"), &app, 1);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 0);
        assert_eq!(steps(&desired), 1, "the app is still one short");
        record_drain_changes(&mut observer, &desired, &runs(&[]), 4, Some(&events)).await;
        assert_eq!(
            changes(&events.read().await.recent(10, None, None)),
            ["started", "drained"]
        );

        // n3 serves: the step is released, and nothing more is said.
        cache.record_serving_instance(&NodeId::new("n3"), &app, 2);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 0);
        assert_eq!(steps(&desired), 0);
        record_drain_changes(&mut observer, &desired, &runs(&[]), 5, Some(&events)).await;
        assert_eq!(
            changes(&events.read().await.recent(10, None, None)),
            ["started", "drained"]
        );
    }

    /// The leader's tick takes a last look at a drain whose record has gone:
    /// a node that finished emptying and was uncordoned inside one tick is
    /// recorded as drained, then as ended, not as ended with work left.
    #[tokio::test]
    async fn a_drain_that_ends_between_ticks_is_judged_by_a_last_look() {
        use crate::bun::events::EventStore;
        use crate::cluster::drain::{DrainWorkload, NodeActivity};

        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(web.clone(), app_spec(100, 1));
        // The pass has already moved web's replica to n2.
        desired
            .scheduling
            .insert(web.clone(), placed_as(&app_spec(100, 1), &[("n2", 1)]));
        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        let mut observer = crate::cluster::drain_events::DrainObserver::default();
        record_drain_changes(&mut observer, &desired, &BTreeMap::new(), 1, Some(&events)).await;
        drain_node(&mut desired, "n1", false);
        // n1 still runs the old replica: it's stopping.
        let stopping = BTreeMap::from([(
            "n1".to_string(),
            Some(NodeActivity {
                replicas: vec![DrainWorkload {
                    app: web.clone(),
                    ordinal: 0,
                }],
                job_chunks: BTreeMap::new(),
            }),
        )]);
        record_drain_changes(&mut observer, &desired, &stopping, 2, Some(&events)).await;

        // Before the next tick it stops, and the operator uncordons.
        desired.drains.clear();
        desired
            .cordons
            .clear("n1", crate::cluster::cordon::CordonReason::Drain);
        let idle = BTreeMap::from([("n1".to_string(), Some(NodeActivity::default()))]);
        record_drain_changes(&mut observer, &desired, &idle, 4, Some(&events)).await;
        let recorded = events.read().await.recent(10, None, None);
        let said: Vec<(&str, &str)> = recorded
            .iter()
            .map(|event| (event.details["change"].as_str(), event.message.as_str()))
            .collect();
        assert_eq!(
            said[1..],
            [
                (
                    "drained",
                    "n1 is drained after 4s: it stays cordoned until relish uncordon n1"
                ),
                ("ended", "drain of n1 ended: the node was drained"),
            ]
        );
    }

    /// The leader's tick records a drain's changes in its events ring: the
    /// drain's own life as `drain` events on the node, each blocked app as
    /// a `placement` decision about that app.
    #[tokio::test]
    async fn the_leaders_tick_records_a_drains_changes() {
        use crate::bun::events::{EventKind, EventStore};

        let db = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(db.clone(), app_with_volume(100));
        desired.scheduling.insert(db.clone(), placed_on(&["n1"]));
        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        let mut observer = crate::cluster::drain_events::DrainObserver::default();
        // n1 is a live member with no fresh report yet.
        let unknown = BTreeMap::from([("n1".to_string(), None)]);
        record_drain_changes(&mut observer, &desired, &unknown, 10, Some(&events)).await;
        assert!(
            events.read().await.recent(10, None, None).is_empty(),
            "no drain yet"
        );

        drain_node(&mut desired, "n1", false);
        record_drain_changes(&mut observer, &desired, &unknown, 10, Some(&events)).await;
        let recorded = events.read().await.recent(10, None, None);
        let kinds: Vec<EventKind> = recorded.iter().map(|event| event.kind).collect();
        assert_eq!(kinds, [EventKind::Drain, EventKind::Placement]);
        assert_eq!(recorded[0].node.as_deref(), Some("n1"));
        assert_eq!(recorded[0].details["change"], "started");
        assert_eq!(recorded[1].app.as_deref(), Some("db"));
        assert_eq!(recorded[1].namespace.as_deref(), Some("default"));
        assert_eq!(recorded[1].details["rule"], "placement.drain_blocked");

        // Uncordoned: the record is gone, and that's the drain ending.
        desired.drains.clear();
        record_drain_changes(&mut observer, &desired, &unknown, 10, Some(&events)).await;
        let recorded = events.read().await.recent(10, None, None);
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[2].kind, EventKind::Drain);
        assert_eq!(recorded[2].details["change"], "ended");
    }

    /// #659 with #3164: the last look at a drain whose record has gone
    /// judges it as the drain it was. A drain started without
    /// `--move-volumes` lists an operator's activated move off its node as
    /// moving cold, and that must not make the last look take it for a
    /// drain that moves volumes: the volume app on the node was blocked,
    /// and the end says so.
    #[tokio::test]
    async fn the_last_look_at_an_ended_drain_knows_whether_it_moved_volumes() {
        use crate::bun::events::EventStore;
        use crate::cluster::drain::NodeActivity;

        let db = AppId::new("db", "default");
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(db.clone(), app_with_volume(100));
        desired.scheduling.insert(db.clone(), placed_on(&["n1"]));
        // alice's move of web off n1 has activated: the replica is n2's.
        desired.apps.insert(web.clone(), app_spec(100, 1));
        desired.scheduling.insert(web.clone(), placed_on(&["n2"]));
        desired.moves.records.insert(
            crate::moves::MoveId(5),
            crate::moves::MoveRecord {
                id: crate::moves::MoveId(5),
                replica: crate::moves::Replica {
                    app: web.clone(),
                    ordinal: 0,
                },
                source: NodeId::new("n1"),
                target: NodeId::new("n2"),
                mode: crate::moves::MoveMode::Cold,
                epoch: 0,
                spec_fingerprint: String::new(),
                phase: crate::moves::MovePhase::Active,
                carries_volumes: false,
                volumes: Vec::new(),
                requested_by: "alice".into(),
                cause: crate::moves::MoveCause::Operator,
                requested_at_unix_ms: 1,
                changed_at_unix_ms: 2,
                imported_bytes: 0,
                imported_entries: 0,
                transfer: None,
                sized_volumes: false,
                reason: None,
                stopped_in: None,
                failover: None,
                restore: None,
            },
        );
        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        let mut observer = crate::cluster::drain_events::DrainObserver::default();
        let idle = BTreeMap::from([("n1".to_string(), Some(NodeActivity::default()))]);
        record_drain_changes(&mut observer, &desired, &idle, 1, Some(&events)).await;
        drain_node(&mut desired, "n1", false);
        record_drain_changes(&mut observer, &desired, &idle, 2, Some(&events)).await;
        let recorded = events.read().await.recent(10, None, None);
        assert_eq!(
            recorded[0].message,
            "drain of n1 started: 1 replica to move cold, 1 replica blocked"
        );

        desired.drains.clear();
        desired
            .cordons
            .clear("n1", crate::cluster::cordon::CordonReason::Drain);
        record_drain_changes(&mut observer, &desired, &idle, 3, Some(&events)).await;
        let recorded = events.read().await.recent(10, None, None);
        let ended = recorded.last().unwrap();
        assert_eq!(ended.details["change"], "ended");
        assert_eq!(
            ended.message,
            "drain of n1 ended with 1 replica still moving cold (default__web-0 to n2, active, \
             requested by alice) and 1 replica blocked: what hadn't moved stays where it is, \
             and a cold move under way carries on (relish move status)"
        );
    }

    /// Drain `node` as the state machine's `DrainStart` does: the record
    /// and its cordon mark, with the forced stops a forced drain records.
    fn drain_node(desired: &mut DesiredState, node: &str, force: bool) {
        let forced_stops = if force {
            crate::cluster::drain::forced_stops(
                desired,
                node,
                crate::cluster::drain::DrainOptions::default(),
            )
        } else {
            Vec::new()
        };
        desired.drains.insert(
            node.to_string(),
            crate::cluster::drain::DrainRecord {
                set_by: "alice".into(),
                owner: crate::cluster::drain::DrainOwner::Operator,
                started_at_unix_secs: 0,
                timeout_secs: 600,
                force,
                forced_stops,
                move_volumes: false,
            },
        );
        desired.cordons.set(
            node,
            crate::cluster::cordon::CordonReason::Drain,
            "alice",
            1,
        );
    }

    /// A drain's step for replica `ordinal` leaving `from`, as the council
    /// holds it.
    fn drain_step(ordinal: u32, from: &str) -> crate::meat::deploy_types::ReplicaStep {
        crate::meat::deploy_types::ReplicaStep {
            ordinal,
            from: from.into(),
            holder: crate::meat::deploy_types::StepHolder::Drain,
            unavailable: 0,
            surge: 1,
            granted_at_unix_ms: 1,
        }
    }

    /// The leader's tick before its pass, for the drain (#3098): plan each
    /// app's replica steps from what `cache` shows serving, and commit
    /// them to its rollout record as the council would. Answers how many
    /// steps it granted.
    fn grant_drain_steps(desired: &mut DesiredState, cache: &ClusterStateCache) -> usize {
        use crate::cluster::drain::{ReplicaView, StepInputs, plan_app_steps};
        let draining: BTreeSet<String> = desired.drains.keys().cloned().collect();
        let mut granted = 0;
        let apps: Vec<AppId> = desired.scheduling.keys().cloned().collect();
        for app in apps {
            let spec = desired.apps[&app].clone();
            let Replicas::Fixed(want) = spec.replicas else {
                continue;
            };
            let replicas: Vec<ReplicaView> = desired.scheduling[&app]
                .iter()
                .map(|p| ReplicaView {
                    ordinal: p.ordinal,
                    node: p.node_id.0.clone(),
                    serving: cache
                        .get_node(&p.node_id)
                        .map(|_| cache.is_serving(&p.node_id, &app, p.ordinal)),
                })
                .collect();
            let rollouts = desired.rollouts.get(&app).cloned().unwrap_or_default();
            let plan = plan_app_steps(&StepInputs {
                want: want as usize,
                max_unavailable: crate::cluster::drain::drain_budget(&spec),
                moves: crate::cluster::drain::surges(&spec),
                roll_unavailable: rollouts.roll_unavailable_in_flight(),
                rollouts: Some(&rollouts),
                replicas: &replicas,
                draining: &draining,
                now_unix_ms: 1,
            });
            if plan.is_empty() {
                continue;
            }
            granted += plan.relocate.len();
            let advance = crate::meat::deploy_types::RolloutAdvance {
                relocate: plan.relocate,
                relocated: plan.relocated,
                ..crate::meat::deploy_types::RolloutAdvance::new(
                    app.clone(),
                    rollouts.generation,
                    1,
                )
            };
            desired
                .rollouts
                .entry(app)
                .or_default()
                .advance(&advance, "unused")
                .unwrap();
        }
        granted
    }

    /// Two fresh nodes and a third, all ready.
    fn three_nodes() -> ClusterStateCache {
        let mut cache = ClusterStateCache::new();
        for name in ["n1", "n2", "n3"] {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        cache
    }

    /// The decision for `app`, as `(node, ordinal)` pairs.
    fn placed_pairs(
        decisions: &[crate::meat::types::SchedulingDecision],
        app: &AppId,
    ) -> Vec<(String, u32)> {
        decisions
            .iter()
            .find(|decision| &decision.app_id == app)
            .map(|decision| {
                decision
                    .placements
                    .iter()
                    .map(|p| (p.node_id.0.clone(), p.ordinal))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// #656: a drain surges a replica off its node. The pass starts the
    /// replacement elsewhere and keeps the old replica running; only once
    /// the replacement serves does the next pass stop the old one. A
    /// single replica never has a moment with nothing serving.
    #[test]
    fn a_drain_starts_the_replacement_before_it_stops_the_replica() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["n1"]));
        drain_node(&mut desired, "n1", false);

        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        let surged = placed_pairs(&decisions, &app);
        assert_eq!(surged.len(), 2, "{surged:?}");
        assert_eq!(
            surged[0],
            ("n1".to_string(), 0),
            "the old one keeps running"
        );
        assert_ne!(surged[1].0, "n1");
        let replacement = surged[1].clone();

        // Committed; the replacement is still starting: nothing changes.
        desired
            .scheduling
            .insert(app.clone(), decisions[0].placements.clone());
        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert!(decisions.is_empty(), "{decisions:?}");

        assert_eq!(grant_drain_steps(&mut desired, &cache), 0, "no step yet");

        // It serves. The pass alone still stops nothing: the leader hasn't
        // committed the replica's step (#3098).
        let serves = |cache: &mut ClusterStateCache| {
            cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
            cache.record_serving_instance(&NodeId::new(&replacement.0), &app, replacement.1);
        };
        let mut cache = three_nodes();
        serves(&mut cache);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert!(decisions.is_empty(), "no step, no stop: {decisions:?}");

        // The leader's next tick commits the step, and its pass stops the
        // old replica.
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        let step = &desired.rollouts[&app].relocating[0];
        assert_eq!(
            (step.ordinal, step.from.as_str(), step.unavailable),
            (0, "n1", 0)
        );
        let mut cache = three_nodes();
        serves(&mut cache);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert_eq!(placed_pairs(&decisions, &app), vec![replacement.clone()]);

        // Committed: the step has done its work and is released.
        desired
            .scheduling
            .insert(app.clone(), decisions[0].placements.clone());
        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new(&replacement.0), &app, replacement.1);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 0);
        assert!(desired.rollouts[&app].relocating.is_empty());
    }

    /// #3098: a rolling deploy's step that may take a replica down leaves
    /// the drain nothing of `max_unavailable` to spend, so the drain's
    /// replica waits for its replacement even though the app's own budget
    /// would let it stop early. Once the rollout's step finishes, it goes.
    #[test]
    fn a_drain_waits_for_a_rollouts_step_that_spends_the_budget() {
        use crate::meat::deploy_types::{
            ClusterRollout, NodeStep, RolloutBudget, RolloutKind, rollout_fingerprint,
        };
        let app = AppId::new("web", "default");
        let mut spec = app_spec(100, 2);
        spec.deploy = Some(toml::from_str("max_surge = 0\nmax_unavailable = 1\n").unwrap());
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec.clone());
        // Surged already: n1's replica, n2's, and the replacement on n3,
        // which is still starting.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        drain_node(&mut desired, "n1", false);
        let fingerprint = rollout_fingerprint(&spec);
        let step = NodeStep {
            node: "n2".into(),
            fingerprint: fingerprint.clone(),
            surge: 0,
            unavailable: 1,
            granted_at_unix_ms: 1,
            finished_at_unix_ms: None,
        };
        desired.rollouts.entry(app.clone()).or_default().active = Some(ClusterRollout {
            id: 1,
            fingerprint,
            image: None,
            kind: RolloutKind::Deploy,
            budget: RolloutBudget {
                max_surge: 0,
                max_unavailable: 1,
            },
            started_at_unix_ms: 1,
            steps: vec![step],
            steps_dropped: 0,
            outcome: None,
            finished_at_unix_ms: None,
        });
        let serving = |cache: &mut ClusterStateCache| {
            cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
            cache.record_serving_instance(&NodeId::new("n2"), &app, 1);
        };
        let mut cache = three_nodes();
        serving(&mut cache);
        assert_eq!(
            grant_drain_steps(&mut desired, &cache),
            0,
            "the rollout's step holds the budget"
        );
        // Even a step committed before the rollout's doesn't stop it.
        let mut early = desired.clone();
        early
            .rollouts
            .get_mut(&app)
            .unwrap()
            .relocating
            .push(drain_step(0, "n1"));
        let decisions = plan_with_cordons(&mut cache, &early, &["n1", "n2", "n3"]);
        assert!(decisions.is_empty(), "{decisions:?}");

        // The rollout's step finishes: the drain may spend the 1.
        desired
            .rollouts
            .get_mut(&app)
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .steps[0]
            .finished_at_unix_ms = Some(2);
        let mut cache = three_nodes();
        serving(&mut cache);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        assert_eq!(desired.rollouts[&app].relocating[0].unavailable, 1);
        assert_eq!(desired.rollouts[&app].unavailable_in_flight(), 1);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        let nodes: Vec<String> = placed_pairs(&decisions, &app)
            .into_iter()
            .map(|(node, _)| node)
            .collect();
        assert_eq!(nodes, ["n2", "n3"]);
    }

    /// Fresh reports from n1, n2 and n3, each running the replicas of
    /// `app` listed for it as `(node, ordinal, healthy)`.
    fn reports_running(app: &AppId, running: &[(&str, u32, bool)]) -> AggregatedState {
        let mut reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: Default::default(),
            reports: HashMap::new(),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        for name in ["n1", "n2", "n3"] {
            let mut node_report = report(4000, 0);
            node_report.node_id = NodeId::new(name);
            for (_, ordinal, healthy) in running.iter().filter(|(node, _, _)| *node == name) {
                let mut instance = running_app(&app.namespace, &app.name, 0, *healthy);
                instance.instance_id = *ordinal;
                instance.port = None;
                node_report.running_apps.push(instance);
            }
            reports.reports.insert(NodeId::new(name), node_report);
            reports.receive_deadlines.insert(
                NodeId::new(name),
                tokio::time::Instant::now() + Duration::from_secs(30),
            );
        }
        reports
    }

    /// #3098, end to end through the leader's own planner: with no rollout
    /// to gate, the tick still plans the app, because a replica of it sits
    /// on a draining node. It commits the replica's step in a
    /// `RolloutAdvance` once the replacement serves, and releases it once
    /// the pass has dropped the replica. A new leader plans from the same
    /// record and grants nothing twice.
    #[test]
    fn the_leaders_tick_commits_a_drains_step_and_releases_it_after_the_pass() {
        use crate::cluster::rollout::rollout_advances;
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        // Surged already: the old replica on n1, its replacement on n2.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2"]));
        let now = tokio::time::Instant::now();
        let serving = reports_running(&app, &[("n1", 0, true), ("n2", 1, true)]);
        assert!(
            rollout_advances(&desired, &serving, now, 5, &mut Default::default()).is_empty(),
            "no drain: steady state"
        );
        drain_node(&mut desired, "n1", false);

        // The replacement is still starting: nothing to commit.
        let starting = reports_running(&app, &[("n1", 0, true), ("n2", 1, false)]);
        assert!(rollout_advances(&desired, &starting, now, 5, &mut Default::default()).is_empty());

        let advances = rollout_advances(&desired, &serving, now, 5, &mut Default::default());
        assert_eq!(advances.len(), 1, "{advances:?}");
        let advance = &advances[0];
        assert!(!advance.changes_rollout());
        assert_eq!(advance.relocate.len(), 1);
        assert_eq!(
            (
                advance.relocate[0].ordinal,
                advance.relocate[0].from.as_str()
            ),
            (0, "n1")
        );
        let current = crate::meat::deploy_types::rollout_fingerprint(&desired.apps[&app]);
        desired
            .rollouts
            .entry(app.clone())
            .or_default()
            .advance(advance, &current)
            .unwrap();
        // Read from the council by any leader, the step isn't granted again.
        assert!(rollout_advances(&desired, &serving, now, 6, &mut Default::default()).is_empty());

        // The pass drops the replica; the next tick releases the step.
        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
        cache.record_serving_instance(&NodeId::new("n2"), &app, 1);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert_eq!(placed_pairs(&decisions, &app), vec![("n2".to_string(), 1)]);
        desired
            .scheduling
            .insert(app.clone(), decisions[0].placements.clone());
        let moved = reports_running(&app, &[("n2", 1, true)]);
        let advances = rollout_advances(&desired, &moved, now, 7, &mut Default::default());
        assert_eq!(advances.len(), 1, "{advances:?}");
        assert_eq!(advances[0].relocated, [0]);
        assert!(advances[0].relocate.is_empty());
        desired
            .rollouts
            .get_mut(&app)
            .unwrap()
            .advance(&advances[0], &current)
            .unwrap();
        assert!(desired.rollouts[&app].relocating.is_empty());
        assert!(rollout_advances(&desired, &moved, now, 8, &mut Default::default()).is_empty());
    }

    /// The review of #3124 (D2): a draining node is passed over by the
    /// rollout only while its replica is really moving. With no room for a
    /// replacement, or once the drain has timed out, the replica isn't
    /// going anywhere soon, so it rolls in place like any other, and the
    /// rollout doesn't stall on the drain.
    #[test]
    fn a_rollout_rolls_a_draining_nodes_replica_in_place_unless_it_is_moving() {
        use crate::cluster::rollout::rollout_advances;
        let app = AppId::new("web", "default");
        let v1 = app_spec(100, 2);
        let mut v2 = v1.clone();
        v2.image = Some("x:2".into());
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), v2);
        desired
            .rollouts
            .entry(app.clone())
            .or_default()
            .release(&v1);
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2"]));
        drain_node(&mut desired, "n1", false);
        let now = tokio::time::Instant::now();
        let granted = |desired: &DesiredState, running: &[(&str, u32, bool)], now_unix_ms: u64| {
            let reports = reports_running(&app, running);
            let advances =
                rollout_advances(desired, &reports, now, now_unix_ms, &mut Default::default());
            advances
                .iter()
                .flat_map(|advance| &advance.grant)
                .map(|step| step.node.clone())
                .collect::<Vec<_>>()
        };

        // No replacement is placed (there was no room): n1's replica isn't
        // moving, so n1 takes the first step, in node order.
        let both = [("n1", 0, true), ("n2", 1, true)];
        assert_eq!(granted(&desired, &both, 5_000), ["n1"]);

        // A replacement is placed on n3: the move is under way, so n1 is
        // passed over and n2 rolls.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        let surged = [("n1", 0, true), ("n2", 1, true)];
        assert_eq!(granted(&desired, &surged, 5_000), ["n2"]);

        // The drain has timed out (it started at 0 with 600 s): the
        // rollout stops waiting for it.
        assert_eq!(granted(&desired, &surged, 601_000), ["n1"]);
    }

    /// While the rollout passes a draining node over, the app's evidence
    /// says what it waits for (the review of #3124): the node, the rollout
    /// and when the drain started. Not when the replica isn't moving.
    #[test]
    fn a_rollout_waiting_for_a_drain_says_so() {
        use crate::cluster::rollout::{RolloutWaitReason, rollout_advances, rollout_waits};
        let app = AppId::new("web", "default");
        let v1 = app_spec(100, 2);
        let mut v2 = v1.clone();
        v2.image = Some("x:2".into());
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), v2.clone());
        desired
            .rollouts
            .entry(app.clone())
            .or_default()
            .release(&v1);
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        drain_node(&mut desired, "n1", false);
        let live: HashSet<String> = ["n1", "n2", "n3"].map(String::from).into();
        assert!(
            rollout_waits(&desired, &app, &live, 5).is_empty(),
            "no rollout in flight yet"
        );
        let reports = reports_running(&app, &[("n1", 0, true), ("n2", 1, true)]);
        let advances = rollout_advances(
            &desired,
            &reports,
            tokio::time::Instant::now(),
            5_000,
            &mut Default::default(),
        );
        let current = crate::meat::deploy_types::rollout_fingerprint(&v2);
        desired
            .rollouts
            .get_mut(&app)
            .unwrap()
            .advance(&advances[0], &current)
            .unwrap();

        let waits = rollout_waits(&desired, &app, &live, 5);
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert_eq!(
            (waits[0].node.as_str(), waits[0].reason, waits[0].rollout),
            ("n1", RolloutWaitReason::Drain, 1)
        );
        // #661: whose drain it waits for says what ends it. alice's is
        // hers; an OS rollout's names the rollout.
        assert_eq!(waits[0].os_rollout, None);
        desired.drains.get_mut("n1").unwrap().owner =
            crate::cluster::drain::DrainOwner::OsRollout {
                rollout_id: "os-3".into(),
            };
        let waits = rollout_waits(&desired, &app, &live, 5);
        assert_eq!(waits[0].os_rollout.as_deref(), Some("os-3"));
        desired.drains.get_mut("n1").unwrap().owner = crate::cluster::drain::DrainOwner::Operator;
        // Past the drain's deadline the rollout no longer waits for it.
        assert!(rollout_waits(&desired, &app, &live, 601).is_empty());
        // Nor while the replica has nowhere to go.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2"]));
        assert!(rollout_waits(&desired, &app, &live, 5).is_empty());
    }

    /// A stopped app's step is released by the leader's tick, though its
    /// rollout is left alone.
    #[test]
    fn the_leaders_tick_releases_a_stopped_apps_drain_step() {
        use crate::cluster::rollout::rollout_advances;
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2"]));
        drain_node(&mut desired, "n1", false);
        desired
            .rollouts
            .entry(app.clone())
            .or_default()
            .relocating
            .push(drain_step(0, "n1"));
        desired.stopped_apps.insert(app.clone());
        let reports = reports_running(&app, &[("n1", 0, true), ("n2", 1, true)]);
        let advances = rollout_advances(
            &desired,
            &reports,
            tokio::time::Instant::now(),
            5,
            &mut Default::default(),
        );
        assert_eq!(advances.len(), 1, "{advances:?}");
        assert_eq!(advances[0].relocated, [0]);
        assert!(advances[0].relocate.is_empty() && !advances[0].changes_rollout());
    }

    /// A stopped app keeps nothing serving, so its replica on a draining
    /// node stops with no step.
    #[test]
    fn a_stopped_apps_replica_leaves_a_draining_node_with_no_step() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["n1"]));
        desired.stopped_apps.insert(app.clone());
        drain_node(&mut desired, "n1", false);
        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert!(decisions[0].placements.is_empty());
    }

    /// #661: an OS rollout drains its node through the same planner, and
    /// the replacement goes to a node the rollout has already updated, even
    /// a fuller one, so it moves once per rollout.
    #[test]
    fn an_os_rollouts_drain_moves_a_replica_to_a_node_already_updated() {
        use crate::os::rollout::OsNodePhase;
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["n1"]));
        let mut rollout = crate::os::rollout::plan(
            "r1",
            "2026.42.0",
            "https://example/os-channel.json",
            "n3",
            ["n1", "n2", "n3"]
                .into_iter()
                .map(|node| {
                    (
                        node.to_string(),
                        format!("{node}:9117"),
                        false,
                        "2026.41.0".to_string(),
                    )
                })
                .collect(),
            0,
        );
        for node in &mut rollout.nodes {
            node.phase = match node.node_id.as_str() {
                "n1" => OsNodePhase::Draining,
                "n2" => OsNodePhase::Done,
                _ => OsNodePhase::Pending,
            };
        }
        desired.os_rollout = Some(rollout);
        desired.cordons.set(
            "n1",
            crate::cluster::cordon::CordonReason::OsRollout,
            "OS rollout r1",
            1,
        );
        drain_node(&mut desired, "n1", false);

        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        // n2 is smaller, so fit alone would pick n3.
        cache.set_node(sched_node("n2", 1000, BTreeMap::new()));
        cache.set_node(sched_node("n3", 4000, BTreeMap::new()));
        cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        let surged = placed_pairs(&decisions, &app);
        assert_eq!(surged.len(), 2, "{surged:?}");
        assert_eq!(surged[0].0, "n1", "the old replica keeps running");
        assert_eq!(surged[1].0, "n2", "{surged:?}");
    }

    /// The budget is the app's replica count less `max_unavailable`: with
    /// three replicas and none to spare, a replica on the drained node
    /// keeps running while another of the app's replicas is down.
    #[test]
    fn a_drain_waits_while_the_app_is_short_of_its_budget() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 3));
        desired
            .scheduling
            .insert(app.clone(), placed_on(&["n1", "n2", "n3"]));
        // The replacement is already placed on n4 and serves, but n3's
        // replica doesn't.
        desired
            .scheduling
            .get_mut(&app)
            .unwrap()
            .push(crate::meat::types::Placement {
                node_id: NodeId::new("n4"),
                resources: Resources::new(100, 0, 0),
                ordinal: 3,
            });
        drain_node(&mut desired, "n1", false);
        let serving = |cache: &mut ClusterStateCache, ordinals: &[(&str, u32)]| {
            for (node, ordinal) in ordinals {
                cache.record_serving_instance(&NodeId::new(*node), &app, *ordinal);
            }
        };
        let mut cache = three_nodes();
        cache.set_node(sched_node("n4", 4000, BTreeMap::new()));
        serving(&mut cache, &[("n1", 0), ("n2", 1), ("n4", 3)]);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 0);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3", "n4"]);
        assert!(
            decisions.is_empty(),
            "n1's replica is still needed: {decisions:?}"
        );

        let mut cache = three_nodes();
        cache.set_node(sched_node("n4", 4000, BTreeMap::new()));
        serving(&mut cache, &[("n1", 0), ("n2", 1), ("n3", 2), ("n4", 3)]);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3", "n4"]);
        let nodes: Vec<String> = placed_pairs(&decisions, &app)
            .into_iter()
            .map(|(node, _)| node)
            .collect();
        assert_eq!(nodes, ["n2", "n3", "n4"]);
    }

    /// With no room anywhere else, the replica stays where it is and the
    /// app is short, not stopped.
    #[test]
    fn a_drain_with_no_room_elsewhere_keeps_the_replica() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(app.clone(), placed_on(&["n1"]));
        drain_node(&mut desired, "n1", false);
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1"]);
        assert!(decisions.is_empty(), "{decisions:?}");
    }

    /// A volume app blocks the drain and stays; a daemon's copy stays. A
    /// forced drain stops the volume app and doesn't start it anywhere
    /// else, since its data is on the drained node.
    #[test]
    fn a_drain_leaves_what_cannot_move_until_it_is_forced() {
        let db = AppId::new("db", "default");
        let mon = AppId::new("mon", "system");
        let mut desired = DesiredState::default();
        desired.apps.insert(db.clone(), app_with_volume(100));
        desired.scheduling.insert(db.clone(), placed_on(&["n1"]));
        desired
            .last_placed_nodes
            .insert(db.clone(), [(0, NodeId::new("n1"))].into());
        let mut daemon = app_spec(100, 1);
        daemon.replicas = Replicas::DaemonSet;
        desired.apps.insert(mon.clone(), daemon);
        desired
            .scheduling
            .insert(mon.clone(), placed_on(&["n1", "n2", "n3"]));
        drain_node(&mut desired, "n1", false);

        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &["n1", "n2", "n3"]);
        assert!(decisions.is_empty(), "{decisions:?}");

        drain_node(&mut desired, "n1", true);
        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &["n1", "n2", "n3"]);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].app_id, db);
        assert!(decisions[0].placements.is_empty(), "stopped, not moved");

        // Committed: it stays stopped while the drain lasts.
        desired.scheduling.insert(db.clone(), Vec::new());
        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &["n1", "n2", "n3"]);
        assert!(decisions.is_empty(), "{decisions:?}");

        // The drain ends: it goes back home.
        desired.drains.clear();
        desired
            .cordons
            .clear("n1", crate::cluster::cordon::CordonReason::Drain);
        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &["n1", "n2", "n3"]);
        assert_eq!(placed_pairs(&decisions, &db), vec![("n1".to_string(), 0)]);
    }

    /// #3227: a forced drain stops a replica no other node can take, and
    /// the app runs one short on purpose until the node is uncordoned. The
    /// scheduler's verdict comes a pass after the drain starts, so the
    /// first `--force` finds nothing waiting and stops nothing; run again,
    /// it stops exactly the stranded replica. A replica that has somewhere
    /// to go still moves, replacement first.
    #[test]
    fn a_forced_drain_stops_the_replica_no_node_can_take_and_moves_the_rest() {
        let web = AppId::new("web", "default");
        let api = AppId::new("api", "default");
        let mut desired = DesiredState::default();
        // Two nodes of 4000m: web's 3000m replicas fill one each, so n2
        // has no room for a second; api's fits anywhere.
        let big = app_spec(3000, 2);
        desired
            .scheduling
            .insert(web.clone(), placed_as(&big, &[("n1", 0), ("n2", 1)]));
        desired.apps.insert(web.clone(), big);
        desired.apps.insert(api.clone(), app_spec(100, 1));
        desired.scheduling.insert(api.clone(), placed_on(&["n1"]));
        let alive = || HashSet::from(["n1", "n2"].map(NodeId::new));
        let fresh = |desired: &DesiredState, serving: &[(&str, &AppId, u32)]| {
            let mut cache = ClusterStateCache::new();
            for name in ["n1", "n2"] {
                cache.set_node(sched_node(name, 4000, BTreeMap::new()));
            }
            for (node, app, ordinal) in serving {
                cache.record_serving_instance(&NodeId::new(*node), app, *ordinal);
            }
            crate::meat::filter::apply_cordons(&mut cache, &desired.cordons);
            cache
        };
        // Commit a pass as the leader does: its placements, and the apps
        // it found short.
        let commit = |desired: &mut DesiredState, plan: PassPlan| {
            for decision in plan.decisions {
                desired
                    .scheduling
                    .insert(decision.app_id, decision.placements);
            }
            desired.unschedulable = plan.unschedulable.into_iter().collect();
        };
        let everything = [("n1", &web, 0), ("n2", &web, 1), ("n1", &api, 0)];

        // The first forced drain: nothing is known to wait yet.
        drain_node(&mut desired, "n1", true);
        assert!(desired.drains["n1"].forced_stops.is_empty());
        let plan = provenance_of(&mut fresh(&desired, &everything), &desired, alive());
        assert_eq!(
            plan.unschedulable[&web].reason,
            crate::meat::types::UnplacedReason::NoRoom
        );
        assert!(placed_pairs(&plan.decisions, &web).is_empty(), "it stays");
        assert_eq!(
            placed_pairs(&plan.decisions, &api),
            vec![("n1".to_string(), 0), ("n2".to_string(), 1)],
            "api surges"
        );
        commit(&mut desired, plan);
        let drain = crate::cluster::drain::status(&desired, "n1", 10, None).unwrap();
        assert_eq!(drain.waiting.len(), 1, "{drain:?}");

        // Forced again: exactly web's replica on n1 is stopped.
        drain_node(&mut desired, "n1", true);
        let stops = desired.drains["n1"].forced_stops.clone();
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert_eq!((&stops[0].app, stops[0].ordinal), (&web, 0));
        assert_eq!(stops[0].blocker, crate::cluster::drain::Blocker::NoNode);
        let plan = provenance_of(&mut fresh(&desired, &everything), &desired, alive());
        assert_eq!(
            placed_pairs(&plan.decisions, &web),
            vec![("n2".to_string(), 1)],
            "stopped at once, and started nowhere else"
        );
        assert!(
            placed_pairs(&plan.decisions, &api).is_empty(),
            "api's replacement doesn't serve yet, so its replica isn't stopped: {:?}",
            plan.decisions
        );
        assert!(!plan.unschedulable.contains_key(&web), "short on purpose");
        commit(&mut desired, plan);

        // api moves as any drained replica does, once its replacement serves.
        let moved = [("n2", &web, 1), ("n1", &api, 0), ("n2", &api, 1)];
        let cache = fresh(&desired, &moved);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        let plan = provenance_of(&mut fresh(&desired, &moved), &desired, alive());
        assert_eq!(
            placed_pairs(&plan.decisions, &api),
            vec![("n2".to_string(), 1)]
        );
        commit(&mut desired, plan);
        let settled = [("n2", &web, 1), ("n2", &api, 1)];
        let plan = provenance_of(&mut fresh(&desired, &settled), &desired, alive());
        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
        assert!(plan.unschedulable.is_empty(), "{:?}", plan.unschedulable);

        // Uncordon: web gets its second replica back.
        desired.drains.clear();
        desired
            .cordons
            .clear("n1", crate::cluster::cordon::CordonReason::Drain);
        let plan = provenance_of(&mut fresh(&desired, &settled), &desired, alive());
        let back = placed_pairs(&plan.decisions, &web);
        assert_eq!(back.len(), 2, "{back:?}");
        assert!(back.iter().any(|(node, _)| node == "n1"), "{back:?}");
    }

    /// #3227: while a forced drain holds a replica stopped, its ordinal is
    /// spoken for. A replica the app adds meanwhile (a scale-up, or a
    /// replacement for one lost elsewhere) takes another one. Reusing it
    /// would put a second replica under the stopped one's name, and the
    /// pass, which never keeps a force-stopped ordinal, would drop and
    /// place that replica again every tick.
    #[test]
    fn a_force_stopped_replicas_ordinal_is_not_reused_while_its_drain_lasts() {
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        // Four wanted, one of them stopped on n1: three run.
        let spec = app_spec(100, 4);
        desired
            .scheduling
            .insert(web.clone(), placed_as(&spec, &[("n2", 1), ("n3", 2)]));
        desired.apps.insert(web.clone(), spec);
        drain_node(&mut desired, "n1", true);
        desired.drains.get_mut("n1").unwrap().forced_stops.push(
            crate::cluster::drain::ForcedStop {
                app: web.clone(),
                ordinal: 0,
                blocker: crate::cluster::drain::Blocker::NoNode,
                reason: Some(crate::meat::types::UnplacedReason::NoRoom),
                replicas_at_stop: 1,
            },
        );

        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &["n1", "n2", "n3"]);
        let ordinals: Vec<u32> = placed_pairs(&decisions, &web)
            .into_iter()
            .map(|(_, ordinal)| ordinal)
            .collect();
        assert_eq!(ordinals, [1, 2, 3], "not web-0, which is stopped on n1");
        desired
            .scheduling
            .insert(web.clone(), decisions[0].placements.clone());
        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &["n1", "n2", "n3"]);
        assert!(decisions.is_empty(), "settled: {decisions:?}");
    }

    /// Review of #3227: an app of two, one replica stopped by a forced
    /// drain and one serving, is scaled to one. The pass keeps the serving
    /// replica (it wanted 1 - 1 = 0 and stopped it), and the uncordon
    /// afterwards starts nothing: the stopped replica was the one retired.
    #[test]
    fn a_scale_down_during_a_forced_drain_keeps_the_serving_replica() {
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        let spec = app_spec(100, 2);
        desired
            .scheduling
            .insert(web.clone(), placed_as(&spec, &[("n2", 1)]));
        desired.apps.insert(web.clone(), spec);
        drain_node(&mut desired, "n1", true);
        desired.drains.get_mut("n1").unwrap().forced_stops.push(
            crate::cluster::drain::ForcedStop {
                app: web.clone(),
                ordinal: 0,
                blocker: crate::cluster::drain::Blocker::NoNode,
                reason: Some(crate::meat::types::UnplacedReason::NoRoom),
                replicas_at_stop: 2,
            },
        );
        let nodes = ["n1", "n2", "n3"];
        assert!(plan_with_cordons(&mut three_nodes(), &desired, &nodes).is_empty());

        // Scaled to one, by the spec and then by the autoscaler.
        let one = app_spec(100, 1);
        desired
            .scheduling
            .insert(web.clone(), placed_as(&one, &[("n2", 1)]));
        desired.apps.insert(web.clone(), one);
        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &nodes);
        assert!(decisions.is_empty(), "web-1 stays: {decisions:?}");
        desired.apps.insert(web.clone(), app_spec(100, 2));
        desired
            .scheduling
            .insert(web.clone(), placed_as(&app_spec(100, 2), &[("n2", 1)]));
        desired.autoscale_overrides.push((web.to_string(), 1));
        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &nodes);
        assert!(decisions.is_empty(), "web-1 stays: {decisions:?}");

        // The drain ends: the retired replica doesn't come back.
        desired.drains.clear();
        desired
            .cordons
            .clear("n1", crate::cluster::cordon::CordonReason::Drain);
        let decisions = plan_with_cordons(&mut three_nodes(), &desired, &nodes);
        assert!(decisions.is_empty(), "nothing starts: {decisions:?}");
    }

    /// The review of #3090 (H1): a leader that has no fresh report from the
    /// drained node, just after a leader change or while its report is
    /// stale within the grace, can't know its replica stopped serving. It
    /// keeps the replica until the replacement serves, so a one-replica app
    /// is never left with nothing serving.
    #[test]
    fn a_drain_keeps_a_replica_whose_node_it_has_no_fresh_report_from() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 1));
        // Surged already: the old replica on n1, its replacement on n2.
        desired.scheduling.insert(
            app.clone(),
            vec![
                placed_on(&["n1"])[0].clone(),
                placed_on(&["n2", "n2"])[1].clone(),
            ],
        );
        drain_node(&mut desired, "n1", false);

        // n1 is alive in gossip, but this leader has no report from it.
        let mut cache = ClusterStateCache::new();
        for name in ["n2", "n3"] {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        assert_eq!(grant_drain_steps(&mut desired, &cache), 0);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert!(
            decisions.is_empty(),
            "the replacement doesn't serve yet: {decisions:?}"
        );

        // The replacement serves: the old replica may go.
        let mut cache = ClusterStateCache::new();
        for name in ["n2", "n3"] {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        cache.record_serving_instance(&NodeId::new("n2"), &app, 1);
        assert_eq!(grant_drain_steps(&mut desired, &cache), 1);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert_eq!(placed_pairs(&decisions, &app), vec![("n2".to_string(), 1)]);
    }

    /// The review of #3090 (M3): a host app with a port rolls out stop-first
    /// on its own node, so its deploys may go one below its count. A drain's
    /// replacement starts on another node, so the drain keeps the app's own
    /// budget: a one-replica host app keeps its replica until the
    /// replacement serves.
    #[test]
    fn a_drain_keeps_a_one_replica_host_app_until_its_replacement_serves() {
        let app = AppId::new("api", "default");
        let spec: AppSpec =
            toml::from_str("exec = \"/usr/bin/api\"\nport = 8080\nreplicas = 1\n").unwrap();
        assert!(spec.runs_on_host());
        let leaving = placed_on(&["n1"]);
        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new("n1"), &app, 0);
        // Even with the leader's step committed, the rule holds.
        let mut rollouts = crate::meat::deploy_types::AppRollouts::default();
        rollouts.relocating.push(drain_step(0, "n1"));
        let retained = retained_leaving(&app, &spec, Some(&rollouts), 1, &leaving, &[], 1, &cache);
        assert_eq!(retained, leaving, "nothing else serves yet");
    }

    /// The review of #3090: uncordoned mid-surge, an app has one placement
    /// too many, and its replacement may hold a lower ordinal than the old
    /// replica (it took a free one). The pass keeps the replicas that serve
    /// and lets the one still starting go, not the other way round.
    #[test]
    fn uncordoning_mid_surge_keeps_the_serving_replicas() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(100, 2));
        // The replacement on n3 took the free ordinal 0; the old replica
        // on n1 is ordinal 2.
        desired.scheduling.insert(
            app.clone(),
            vec![
                placed_on(&["n3"])[0].clone(),
                placed_on(&["n1", "n2"])[1].clone(),
                placed_on(&["x", "y", "n1"])[2].clone(),
            ],
        );
        let mut cache = three_nodes();
        cache.record_serving_instance(&NodeId::new("n2"), &app, 1);
        cache.record_serving_instance(&NodeId::new("n1"), &app, 2);
        let decisions = plan_with_cordons(&mut cache, &desired, &["n1", "n2", "n3"]);
        assert_eq!(
            placed_pairs(&decisions, &app),
            vec![("n2".to_string(), 1), ("n1".to_string(), 2)]
        );
    }

    /// A drained node that dies loses its replicas the way any dead node
    /// does: the drain doesn't hold what can't move there forever, and a
    /// moving replica is replaced, not waited for.
    #[test]
    fn a_drained_node_that_dies_loses_its_work_like_any_dead_node() {
        let web = AppId::new("web", "default");
        let cache_app = AppId::new("cache", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(web.clone(), app_spec(100, 1));
        desired.scheduling.insert(web.clone(), placed_on(&["n1"]));
        desired
            .apps
            .insert(cache_app.clone(), app_with_host_path(100));
        desired
            .scheduling
            .insert(cache_app.clone(), placed_on(&["n1"]));
        drain_node(&mut desired, "n1", false);

        let mut cache = ClusterStateCache::new();
        for name in ["n2", "n3"] {
            cache.set_node(sched_node(name, 4000, BTreeMap::new()));
        }
        let decisions = plan_with_cordons(&mut cache, &desired, &["n2", "n3"]);
        for app in [&web, &cache_app] {
            let placed = placed_pairs(&decisions, app);
            assert_eq!(placed.len(), 1, "{app}: {decisions:?}");
            assert_ne!(placed[0].0, "n1", "{app}: {decisions:?}");
        }
    }

    /// Daemon convergence: a daemon app fans out to every eligible node, so
    /// adding a node grows the placement on the next pass.
    #[test]
    fn daemon_app_gains_a_placement_when_a_node_joins() {
        let mut desired = DesiredState::default();
        let a = AppId::new("mon", "system");
        let mut spec = app_spec(100, 1);
        spec.replicas = Replicas::DaemonSet;
        desired.apps.insert(a.clone(), spec);

        // First pass: two nodes.
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(decisions[0].placements.len(), 2);
        // Record the placement as committed.
        desired
            .scheduling
            .insert(a.clone(), decisions[0].placements.clone());

        // A node joins: the daemon must gain a third instance.
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n3", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2"), NodeId::new("n3")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(
            decisions[0].placements.len(),
            3,
            "daemon should gain a placement on the new node"
        );
    }

    /// M25b: a daemon set with an ineligible (not-ready) alive node converges
    /// once it's placed on every *eligible* node — it must not re-commit an
    /// identical decision every tick.
    #[test]
    fn daemon_converges_against_the_eligible_node_set_not_all_alive() {
        let mut desired = DesiredState::default();
        let a = AppId::new("mon", "system");
        let mut spec = app_spec(100, 1);
        spec.replicas = Replicas::DaemonSet;
        desired.apps.insert(a.clone(), spec);

        // Two nodes ready, one alive-but-not-ready (ineligible).
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let mut not_ready = sched_node("n3", 4000, BTreeMap::new());
        not_ready.ready = false;
        cache.set_node(not_ready);
        let alive = HashSet::from([NodeId::new("n1"), NodeId::new("n2"), NodeId::new("n3")]);

        // First pass places on the two eligible nodes.
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(
            decisions[0].placements.len(),
            2,
            "placed on the eligible nodes"
        );
        desired
            .scheduling
            .insert(a.clone(), decisions[0].placements.clone());

        // Second pass: the committed placements already cover every eligible
        // node, so the daemon is converged and produces NO new decision — no
        // per-tick Raft churn.
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("n1", 4000, BTreeMap::new()));
        cache.set_node(sched_node("n2", 4000, BTreeMap::new()));
        let mut not_ready = sched_node("n3", 4000, BTreeMap::new());
        not_ready.ready = false;
        cache.set_node(not_ready);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert!(
            decisions.is_empty(),
            "a daemon covering every eligible node must not re-plan: {decisions:?}"
        );
    }

    /// M26: the autoscaler metric match is namespace-qualified and exact — it
    /// no longer pools distinct apps by a bare-name substring.
    #[test]
    fn autoscale_metric_match_is_namespace_qualified_and_exact() {
        let web_prod = AppId::new("web", "prod");
        // Exact qualified match.
        assert!(aggregate_is_for_app(
            r#"{"app":"prod/web","pid":"12"}"#,
            &web_prod
        ));
        // A different namespace's same-named app must NOT match.
        assert!(!aggregate_is_for_app(r#"{"app":"staging/web"}"#, &web_prod));
        // A substring collision (webhook) must NOT match.
        assert!(!aggregate_is_for_app(
            r#"{"app":"prod/webhook"}"#,
            &web_prod
        ));
        // Missing/omitted app label, and non-JSON, don't match.
        assert!(!aggregate_is_for_app(r#"{"pid":"12"}"#, &web_prod));
        assert!(!aggregate_is_for_app("not json", &web_prod));
    }

    /// M25a, revised by D29 (#702): a partially placed app used to be thrown
    /// away whole, so its reservations had to be undone before they starved
    /// later apps. Now the replica that fits is committed and its
    /// reservation is real: a later app that needs the same room is short,
    /// and the pass says so for both.
    #[test]
    fn a_partly_placed_app_keeps_its_replica_and_later_apps_see_it() {
        // One node with room for exactly one 600m replica.
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("solo", 1000, BTreeMap::new()));
        let members = PassMembers {
            alive: HashSet::from([NodeId::new("solo")]),
            ..Default::default()
        };

        let mut desired = DesiredState::default();
        // App "a" wants 2 replicas of 600m and sorts before "b".
        let a = AppId::new("a", "prod");
        let b = AppId::new("b", "prod");
        desired.apps.insert(a.clone(), app_spec(600, 2));
        desired.apps.insert(b.clone(), app_spec(600, 1));

        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        assert_eq!(plan.decisions[0].app_id, a);
        assert_eq!(plan.decisions[0].placements.len(), 1);
        assert_eq!(plan.unschedulable[&a].placed, 1);
        assert_eq!(plan.unschedulable[&b].placed, 0);
    }

    /// C12: a namespace quota must count already-converged apps, so a new app
    /// that pushes the namespace over budget is rejected. Before seeding the
    /// ledger from committed state, the converged app contributed nothing and
    /// the new app was admitted against a clean slate.
    #[test]
    fn converged_apps_count_against_the_namespace_quota() {
        let mut cache = ClusterStateCache::new();
        // Ample node capacity — the only limit under test is the quota.
        cache.set_node(sched_node("big", 100_000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("big")]);

        let mut desired = DesiredState::default();
        let a = AppId::new("a", "prod");
        let b = AppId::new("b", "prod");
        desired.apps.insert(a.clone(), app_spec(600, 1));
        desired.apps.insert(b.clone(), app_spec(600, 1));
        // App "a" is already converged on the live, ready node.
        desired.scheduling.insert(
            a.clone(),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("big"),
                resources: Resources::new(600, 0, 0),
                ordinal: 0,
            }],
        );

        // prod budget: 1000m — fits one 600m app, not two.
        let quota = NamespaceQuota {
            namespace: "prod".to_string(),
            max_cpu_millicores: Some(1000),
            max_memory_bytes: None,
            max_gpus: None,
            max_apps: None,
            max_replicas: None,
        };
        let mut quotas = QuotaLedger::new(HashMap::from([("prod".to_string(), quota)]));

        let decisions = plan_scheduling_pass(&mut cache, &desired, &alive, &mut quotas);

        // "a" is converged (no new decision); "b" is rejected because a's
        // 600m already fills the 1000m budget. Nothing new is scheduled.
        assert!(
            !decisions.iter().any(|d| d.app_id == b),
            "the new app must be rejected once the converged app is counted: {decisions:?}"
        );
    }

    /// A placement whose node has left is stale, so the app is re-planned.
    #[test]
    fn departed_node_placement_is_replanned() {
        let mut desired = DesiredState::default();
        let a = AppId::new("web", "prod");
        desired.apps.insert(a.clone(), app_spec(100, 1));
        // Committed placement points at a node that is no longer alive.
        desired.scheduling.insert(
            a.clone(),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("gone"),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        );

        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("live", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("live")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(decisions.len(), 1, "departed placement must be re-planned");
        assert_eq!(decisions[0].placements[0].node_id, NodeId::new("live"));
    }

    #[test]
    fn egress_placement_is_replanned_when_node_loses_enforcement() {
        let mut desired = DesiredState::default();
        let app = AppId::new("payer", "prod");
        let mut spec = app_spec(100, 1);
        spec.egress = Some(crate::config::app::EgressSpec {
            allow: vec!["192.0.2.10:443".to_string()],
            allow_franchise: Vec::new(),
        });
        desired.apps.insert(app.clone(), spec);
        desired.scheduling.insert(
            app.clone(),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("lost-hooks"),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        );

        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("lost-hooks", 4000, BTreeMap::new()));
        let mut capable = sched_node("guarded", 4000, BTreeMap::new());
        capable.capabilities.egress = crate::sesame::egress::EgressEnforcementCapability {
            connect_ipv4: true,
            connect_ipv6: true,
            udp_ipv4: true,
            udp_ipv6: true,
            pre_start: true,
        };
        cache.set_node(capable);
        let alive = HashSet::from([NodeId::new("lost-hooks"), NodeId::new("guarded")]);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert_eq!(decisions.len(), 1, "capability loss must force a re-plan");
        assert_eq!(decisions[0].placements[0].node_id, NodeId::new("guarded"));
    }

    #[test]
    fn dns_placement_is_replanned_when_node_loses_resolver_capability() {
        let mut desired = DesiredState::default();
        let app = AppId::new("client", "prod");
        desired.apps.insert(app.clone(), app_spec(100, 1));
        desired.scheduling.insert(
            app.clone(),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("dns-lost"),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        );

        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("dns-lost", 4000, BTreeMap::new()));
        let mut capable = sched_node("dns-ready", 4000, BTreeMap::new());
        capable.capabilities.dns = crate::onion::dns::DnsCapability {
            enabled: true,
            ready: true,
            ipv4: true,
            ipv6: false,
            workload_reachable: true,
        };
        cache.set_node(capable);
        let alive = HashSet::from([NodeId::new("dns-lost"), NodeId::new("dns-ready")]);

        let decisions = plan_scheduling_pass_with_dns(
            &mut cache,
            &desired,
            &alive,
            &HashSet::new(),
            &mut QuotaLedger::default(),
            true,
            &HashSet::new(),
        );

        assert_eq!(decisions.len(), 1, "DNS capability loss must re-plan");
        assert_eq!(decisions[0].placements[0].node_id, NodeId::new("dns-ready"));
    }

    #[test]
    fn dns_requirement_stays_fail_closed_when_all_capability_leases_are_absent() {
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(AppId::new("client", "prod"), app_spec(100, 1));

        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node(
            "reported-but-no-dns-lease",
            4000,
            BTreeMap::new(),
        ));
        let alive = HashSet::from([NodeId::new("reported-but-no-dns-lease")]);

        let decisions = plan_scheduling_pass_with_dns(
            &mut cache,
            &desired,
            &alive,
            &HashSet::new(),
            &mut QuotaLedger::default(),
            true,
            &HashSet::new(),
        );
        assert!(
            decisions.is_empty(),
            "losing every DNS lease must not be interpreted as DNS being disabled"
        );
    }

    /// Quota rejection: a namespace over its CPU budget gets its app refused.
    #[test]
    fn quota_over_budget_app_is_rejected() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("big", 10000, BTreeMap::new()));

        let mut desired = DesiredState::default();
        let a = AppId::new("greedy", "prod");
        desired.apps.insert(a.clone(), app_spec(800, 2)); // 1600m requested

        let quota = NamespaceQuota {
            namespace: "prod".to_string(),
            max_cpu_millicores: Some(1000),
            max_memory_bytes: None,
            max_gpus: None,
            max_apps: None,
            max_replicas: None,
        };
        let mut quotas = QuotaLedger::new(std::collections::HashMap::from([(
            "prod".to_string(),
            quota,
        )]));

        let alive = HashSet::from([NodeId::new("big")]);
        let decisions = plan_scheduling_pass(&mut cache, &desired, &alive, &mut quotas);
        assert!(
            decisions.is_empty(),
            "an app over its namespace quota must be refused: {decisions:?}"
        );
    }

    /// The T6 handoff: a quota built from *desired-state namespaces*
    /// (not a hand-injected table) rejects an over-budget app on the
    /// apply path. This is what `ledger_from_namespaces` at
    /// `orchestrate.rs:150` lights up.
    #[test]
    fn desired_state_namespace_quota_rejects_over_budget_app() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("big", 10000, BTreeMap::new()));

        let mut desired = DesiredState::default();
        desired.namespaces.insert(
            "prod".to_string(),
            crate::config::NamespaceSpec {
                cpu: Some("1000m".to_string()),
                memory: None,
                gpu: None,
                max_apps: None,
                max_replicas: None,
                secret_key: false,
            },
        );
        let a = AppId::new("greedy", "prod");
        desired.apps.insert(a.clone(), app_spec(800, 2)); // 1600m > 1000m

        let mut quotas = crate::meat::quota::ledger_from_namespaces(&desired.namespaces);
        let alive = HashSet::from([NodeId::new("big")]);
        let decisions = plan_scheduling_pass(&mut cache, &desired, &alive, &mut quotas);
        assert!(
            decisions.is_empty(),
            "namespace budget from desired state must reject the app: {decisions:?}"
        );
    }

    /// An over-quota app passes validation and `relish apply` writes it to
    /// desired state, but the leader's scheduling pass never places it. The
    /// pass says why, so the leader can record the reason in council state
    /// (#326) instead of leaving only a line in its log.
    #[test]
    fn over_quota_app_is_not_placed_and_the_pass_says_why() {
        let config = crate::config::Config::parse(
            r#"
            [namespace.prod]
            cpu = "1000m"

            [app.greedy]
            image = "x:1"
            namespace = "prod"
            replicas = 2
            cpu = "800m"
        "#,
        )
        .unwrap();
        config
            .validate_against(&[])
            .expect("apply-time validation doesn't check the budget");

        let mut desired = DesiredState::default();
        for write in crate::council::apply::config_to_desired_writes(&config) {
            match write {
                crate::council::types::RaftRequest::NamespaceSpec { name, spec } => {
                    desired.namespaces.insert(name, *spec);
                }
                crate::council::types::RaftRequest::AppSpec { app_id, spec } => {
                    desired.apps.insert(app_id, *spec);
                }
                other => panic!("unexpected write for this config: {other:?}"),
            }
        }
        let greedy = AppId::new("greedy", "prod");
        assert!(
            desired.apps.contains_key(&greedy),
            "apply writes the over-quota app to desired state"
        );

        let plan = quota_pass(&desired);
        assert!(
            plan.decisions.is_empty(),
            "the scheduling pass leaves the over-quota app unplaced: {:?}",
            plan.decisions
        );
        assert_eq!(
            plan.quota_blocked.get(&greedy),
            Some(&crate::meat::quota::QuotaError::CpuExceeded {
                namespace: "prod".to_string(),
                current: 0,
                requested: 1600,
                limit: 1000,
            }),
            "the pass records why the app isn't placed"
        );
    }

    /// Plan one pass on a roomy node with the quotas `desired` declares.
    fn quota_pass(desired: &DesiredState) -> PassPlan {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("big", 10000, BTreeMap::new()));
        let mut quotas = crate::meat::quota::ledger_from_namespaces(&desired.namespaces);
        let members = PassMembers {
            alive: HashSet::from([NodeId::new("big")]),
            ..Default::default()
        };
        plan_pass(&mut cache, desired, &members, &mut quotas, false)
    }

    fn cpu_namespace(cpu: &str) -> crate::config::NamespaceSpec {
        crate::config::NamespaceSpec {
            cpu: Some(cpu.to_string()),
            memory: None,
            gpu: None,
            max_apps: None,
            max_replicas: None,
            secret_key: false,
        }
    }

    /// Growing the namespace's budget clears the reason on the next pass,
    /// and the app is placed.
    #[test]
    fn quota_block_clears_once_the_namespace_quota_grows() {
        let mut desired = DesiredState::default();
        desired
            .namespaces
            .insert("prod".to_string(), cpu_namespace("1000m"));
        let greedy = AppId::new("greedy", "prod");
        desired.apps.insert(greedy.clone(), app_spec(800, 2));
        assert!(quota_pass(&desired).quota_blocked.contains_key(&greedy));

        desired
            .namespaces
            .insert("prod".to_string(), cpu_namespace("2000m"));
        let plan = quota_pass(&desired);
        assert!(plan.quota_blocked.is_empty(), "{:?}", plan.quota_blocked);
        assert_eq!(plan.decisions.len(), 1, "the app now fits and is placed");
    }

    /// Removing the apps that used the budget clears the reason too.
    #[test]
    fn quota_block_clears_once_other_apps_leave_the_namespace() {
        let mut desired = DesiredState::default();
        desired
            .namespaces
            .insert("prod".to_string(), cpu_namespace("1000m"));
        let first = AppId::new("a-first", "prod");
        let second = AppId::new("b-second", "prod");
        desired.apps.insert(first.clone(), app_spec(600, 1));
        desired.apps.insert(second.clone(), app_spec(600, 1));

        let plan = quota_pass(&desired);
        assert!(!plan.quota_blocked.contains_key(&first));
        assert!(
            matches!(
                plan.quota_blocked.get(&second),
                Some(crate::meat::quota::QuotaError::CpuExceeded { current: 600, .. })
            ),
            "the second app is blocked by the first one's usage: {:?}",
            plan.quota_blocked
        );

        desired.apps.remove(&first);
        let plan = quota_pass(&desired);
        assert!(plan.quota_blocked.is_empty(), "{:?}", plan.quota_blocked);
        assert_eq!(plan.decisions.len(), 1);
    }

    /// The leader proposes a `QuotaBlocked` write only when the set of
    /// blocked apps or a reason changes. Every pass recomputes it, so an
    /// unconditional write would churn the Raft log once a tick.
    #[test]
    fn an_unchanged_quota_block_writes_nothing() {
        let greedy = AppId::new("greedy", "prod");
        let reason = |current| crate::meat::quota::QuotaError::CpuExceeded {
            namespace: "prod".to_string(),
            current,
            requested: 1600,
            limit: 1000,
        };
        let recorded = HashMap::from([(greedy.clone(), reason(0))]);

        let same = BTreeMap::from([(greedy.clone(), reason(0))]);
        assert_eq!(quota_blocked_update(&recorded, &same), None);

        let moved = BTreeMap::from([(greedy.clone(), reason(200))]);
        assert_eq!(
            quota_blocked_update(&recorded, &moved),
            Some(RaftRequest::QuotaBlocked {
                blocked: vec![(greedy.clone(), reason(200))],
            }),
            "a changed reason is written"
        );

        assert_eq!(
            quota_blocked_update(&recorded, &BTreeMap::new()),
            Some(RaftRequest::QuotaBlocked { blocked: vec![] }),
            "an app that fits again is cleared"
        );
        assert_eq!(
            quota_blocked_update(&HashMap::new(), &BTreeMap::new()),
            None,
            "nothing blocked and nothing recorded writes nothing"
        );
    }

    /// Run several passes over the same over-quota state, applying what the
    /// leader would write after each: the first records the block, and the
    /// rest find nothing to write.
    #[test]
    fn a_steady_over_quota_cluster_stops_writing_after_the_first_pass() {
        let mut desired = DesiredState::default();
        desired
            .namespaces
            .insert("prod".to_string(), cpu_namespace("1000m"));
        desired
            .apps
            .insert(AppId::new("greedy", "prod"), app_spec(800, 2));

        let first = quota_pass(&desired);
        let Some(RaftRequest::QuotaBlocked { blocked }) =
            quota_blocked_update(&desired.quota_blocked, &first.quota_blocked)
        else {
            panic!("the first pass records the block");
        };
        desired.quota_blocked = blocked.into_iter().collect();

        for _ in 0..3 {
            let again = quota_pass(&desired);
            assert_eq!(
                quota_blocked_update(&desired.quota_blocked, &again.quota_blocked),
                None
            );
        }
    }

    /// A namespace with headroom admits the app.
    #[test]
    fn desired_state_namespace_quota_admits_app_that_fits() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("big", 10000, BTreeMap::new()));

        let mut desired = DesiredState::default();
        desired.namespaces.insert(
            "prod".to_string(),
            crate::config::NamespaceSpec {
                cpu: Some("2000m".to_string()),
                memory: None,
                gpu: None,
                max_apps: None,
                max_replicas: None,
                secret_key: false,
            },
        );
        let a = AppId::new("modest", "prod");
        desired.apps.insert(a.clone(), app_spec(400, 2)); // 800m < 2000m

        let mut quotas = crate::meat::quota::ledger_from_namespaces(&desired.namespaces);
        let alive = HashSet::from([NodeId::new("big")]);
        let decisions = plan_scheduling_pass(&mut cache, &desired, &alive, &mut quotas);
        assert_eq!(
            decisions.len(),
            1,
            "an app within its namespace budget must be admitted"
        );
    }

    // -- #2462: quota counts every committed replica -------------------------

    /// App `a` runs three replicas and asks for five, which the quota
    /// refuses. Its three still run, so a new app `b` can't take their room.
    #[test]
    fn a_quota_blocked_scale_up_still_counts_its_running_replicas() {
        let mut desired = DesiredState::default();
        desired
            .namespaces
            .insert("prod".to_string(), cpu_namespace("4000m"));
        let a = AppId::new("a", "prod");
        let b = AppId::new("b", "prod");
        desired.apps.insert(a.clone(), app_spec(1000, 5));
        desired.scheduling.insert(
            a.clone(),
            (0..3)
                .map(|ordinal| crate::meat::types::Placement {
                    node_id: NodeId::new("big"),
                    resources: Resources::new(1000, 0, 0),
                    ordinal,
                })
                .collect(),
        );
        desired.apps.insert(b.clone(), app_spec(1000, 2));

        let plan = quota_pass(&desired);

        assert!(
            plan.quota_blocked.contains_key(&a),
            "{:?}",
            plan.quota_blocked
        );
        assert!(
            plan.quota_blocked.contains_key(&b),
            "b must not take the room a's running replicas use: {:?}",
            plan.quota_blocked
        );
        assert!(
            !plan.decisions.iter().any(|d| d.app_id == b),
            "{:?}",
            plan.decisions
        );
    }

    /// The scale-up is refused for the replicas it adds, not for the ones
    /// that already run: three of five fit, so the refusal asks for two.
    #[test]
    fn a_quota_blocked_scale_up_is_refused_for_its_growth_only() {
        let mut desired = DesiredState::default();
        desired
            .namespaces
            .insert("prod".to_string(), cpu_namespace("4000m"));
        let a = AppId::new("a", "prod");
        desired.apps.insert(a.clone(), app_spec(1000, 5));
        desired.scheduling.insert(
            a.clone(),
            (0..3)
                .map(|ordinal| crate::meat::types::Placement {
                    node_id: NodeId::new("big"),
                    resources: Resources::new(1000, 0, 0),
                    ordinal,
                })
                .collect(),
        );

        let plan = quota_pass(&desired);

        assert_eq!(
            plan.quota_blocked.get(&a),
            Some(&crate::meat::quota::QuotaError::CpuExceeded {
                namespace: "prod".to_string(),
                current: 3000,
                requested: 2000,
                limit: 4000,
            })
        );
    }

    /// Two apps whose only node died are re-placed, not re-admitted as if
    /// they were new: a third app still finds the namespace's two app
    /// slots taken.
    #[test]
    fn max_apps_counts_existing_apps_that_are_being_rescheduled() {
        let mut desired = DesiredState::default();
        desired.namespaces.insert(
            "prod".to_string(),
            crate::config::NamespaceSpec {
                cpu: None,
                memory: None,
                gpu: None,
                max_apps: Some(2),
                max_replicas: None,
                secret_key: false,
            },
        );
        let (a, b, c) = (
            AppId::new("a", "prod"),
            AppId::new("b", "prod"),
            AppId::new("c", "prod"),
        );
        for app in [&a, &b] {
            let spec = app_spec(100, 1);
            desired
                .scheduling
                .insert(app.clone(), placed_as(&spec, &[("gone", 0)]));
            desired.apps.insert(app.clone(), spec);
        }
        desired.apps.insert(c.clone(), app_spec(100, 1));

        let plan = quota_pass(&desired);

        assert!(
            matches!(
                plan.quota_blocked.get(&c),
                Some(crate::meat::quota::QuotaError::MaxAppsExceeded { current: 2, .. })
            ),
            "{:?}",
            plan.quota_blocked
        );
        assert!(!plan.quota_blocked.contains_key(&a));
        assert!(!plan.quota_blocked.contains_key(&b));
    }

    /// A namespace pushed over its quota (the quota shrank) still re-places
    /// a replica lost with its node: nothing new runs, so nothing is refused.
    #[test]
    fn an_over_quota_namespace_still_replaces_a_lost_replica() {
        let mut desired = DesiredState::default();
        desired
            .namespaces
            .insert("prod".to_string(), cpu_namespace("1000m"));
        let a = AppId::new("a", "prod");
        let spec = app_spec(1000, 2);
        desired
            .scheduling
            .insert(a.clone(), placed_as(&spec, &[("big", 0), ("gone", 1)]));
        desired.apps.insert(a.clone(), spec);

        let plan = quota_pass(&desired);

        assert!(plan.quota_blocked.is_empty(), "{:?}", plan.quota_blocked);
        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        assert!(nodes_of(&plan.decisions[0]).iter().all(|n| *n == "big"));
    }

    // -- #2434: the autoscaler forgets apps that stopped autoscaling ---------

    #[test]
    fn an_app_that_stopped_autoscaling_is_forgotten() {
        use crate::meat::autoscaler::{AutoscaleDecision, AutoscaleTracker};
        let web = AppId::new("web", "default");
        let mut tracker = AutoscaleTracker::default();
        tracker.get_or_insert(&web, 2);
        tracker.apply_decision(
            &AutoscaleDecision {
                app_id: web.clone(),
                from: 2,
                to: 6,
                reason: "cpu".into(),
            },
            std::time::Instant::now(),
        );

        // `web` was deleted, then applied again without `[autoscale]`.
        let mut desired = DesiredState::default();
        desired.apps.insert(web.clone(), app_spec(100, 2));
        let mut gaps = crate::meat::autoscaler::MetricsGapTracker::default();
        let start = std::time::Instant::now();
        let grace = Duration::from_secs(180);
        gaps.observe(&web, false, grace, start);
        forget_unscaled_apps(&mut tracker, &mut gaps, &desired);

        let state = tracker.get_or_insert(&web, 2);
        assert_eq!(state.last_scale_event, None, "no cooldown carries over");
        assert_eq!(state.current_replicas, 2);
        // Nor does a metrics gap: one later counts from its own start.
        assert_eq!(
            gaps.observe(&web, false, grace, start + Duration::from_secs(200)),
            None
        );
    }

    // -- #2476: a reported GPU instance is counted once ----------------------

    #[test]
    fn a_reported_gpu_instance_is_not_reserved_a_second_time() {
        let members = vec![member("gpu", 1)];
        let mut gpu = report(4000, 0);
        gpu.resource_usage.gpu_total = 2;
        gpu.resource_usage.gpu_used = 1;
        let mut train = running_app("default", "train", 31000, true);
        train.port = None;
        gpu.running_apps.push(train);
        let reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: HashMap::from([(
                NodeId::new("gpu"),
                tokio::time::Instant::now() + Duration::from_secs(30),
            )]),
            reports: HashMap::from([(NodeId::new("gpu"), gpu)]),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        let mut cache = build_cluster_cache(&members, &reports);
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            AppId::new("train", "default"),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("gpu"),
                resources: Resources::new(0, 0, 1),
                ordinal: 0,
            }],
        );

        crate::meat::admission::reserve_commitments(&mut cache, &desired);

        assert_eq!(
            cache.get_node(&NodeId::new("gpu")).unwrap().allocated.gpus,
            1
        );
    }

    /// A committed GPU instance the node hasn't reported yet is reserved
    /// in full: its GPUs aren't in the node's reported total.
    #[test]
    fn an_unreported_gpu_instance_is_reserved() {
        let members = vec![member("gpu", 1)];
        let mut gpu = report(4000, 0);
        gpu.resource_usage.gpu_total = 2;
        let reports = AggregatedState {
            news: 0,
            received_at: Default::default(),
            leadership_epoch: None,
            receive_deadlines: HashMap::from([(
                NodeId::new("gpu"),
                tokio::time::Instant::now() + Duration::from_secs(30),
            )]),
            reports: HashMap::from([(NodeId::new("gpu"), gpu)]),
            stale_nodes: Default::default(),
            stale_since: Default::default(),
            capability_overdue_since: Default::default(),
            capabilities: HashMap::new(),
            readiness: HashMap::new(),
        };
        let mut cache = build_cluster_cache(&members, &reports);
        let mut desired = DesiredState::default();
        desired.scheduling.insert(
            AppId::new("train", "default"),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("gpu"),
                resources: Resources::new(0, 0, 1),
                ordinal: 0,
            }],
        );

        crate::meat::admission::reserve_commitments(&mut cache, &desired);

        assert_eq!(
            cache.get_node(&NodeId::new("gpu")).unwrap().allocated.gpus,
            1
        );
    }

    // -- #2366: a pass never plans more than the council admits ------------

    /// `count` one-replica apps named `app-0000` onwards on one huge node.
    fn many_apps(count: usize) -> (ClusterStateCache, DesiredState, HashSet<NodeId>) {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("big", 10_000_000, BTreeMap::new()));
        let mut desired = DesiredState::default();
        for i in 0..count {
            desired
                .apps
                .insert(AppId::new(format!("app-{i:04}"), "default"), app_spec(1, 1));
        }
        (cache, desired, HashSet::from([NodeId::new("big")]))
    }

    /// Commit `decisions` the way the state machine applies them.
    fn commit(desired: &mut DesiredState, decisions: Vec<crate::meat::types::SchedulingDecision>) {
        for decision in decisions {
            desired
                .scheduling
                .insert(decision.app_id, decision.placements);
        }
    }

    /// 5,000 apps that each need a placement make a pass the council would
    /// refuse whole, every tick. The planner stops at the council's limit.
    #[test]
    fn a_pass_never_plans_more_than_the_state_machine_admits() {
        let (mut cache, desired, alive) = many_apps(5000);
        let members = PassMembers {
            alive,
            ..Default::default()
        };
        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        assert_eq!(plan.decisions.len(), crate::meat::types::MAX_PASS_DECISIONS);
        assert_eq!(plan.deferred, 5000 - crate::meat::types::MAX_PASS_DECISIONS);
        assert_eq!(plan.decisions[0].app_id, AppId::new("app-0000", "default"));
    }

    /// The apps a full pass left out are planned by the next one, and the
    /// one after that has nothing left to do.
    #[test]
    fn apps_left_out_of_a_full_pass_are_planned_on_the_next_one() {
        let (mut cache, mut desired, alive) = many_apps(5000);
        let first = plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        commit(&mut desired, first);

        let (mut cache, _, _) = many_apps(0);
        let second =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(second.len(), 5000 - crate::meat::types::MAX_PASS_DECISIONS);
        assert!(
            second
                .iter()
                .all(|d| !desired.scheduling.contains_key(&d.app_id)),
            "the second pass plans only the apps the first left out"
        );
        commit(&mut desired, second);

        let (mut cache, _, _) = many_apps(0);
        let third = plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert!(third.is_empty(), "{} decisions", third.len());
        assert_eq!(desired.scheduling.len(), 5000);
    }

    /// 140 daemon sets on 1,000 nodes carry 140,000 placements, more than a
    /// pass may hold. The pass takes as many whole daemon sets as fit.
    #[test]
    fn a_pass_never_plans_more_placements_than_the_state_machine_admits() {
        let mut cache = ClusterStateCache::new();
        let mut alive = HashSet::new();
        for i in 0..1000 {
            let name = format!("n{i:04}");
            cache.set_node(sched_node(&name, 1_000_000, BTreeMap::new()));
            alive.insert(NodeId::new(&name));
        }
        let mut desired = DesiredState::default();
        for i in 0..140 {
            let mut spec = app_spec(1, 1);
            spec.replicas = Replicas::DaemonSet;
            desired
                .apps
                .insert(AppId::new(format!("daemon-{i:03}"), "default"), spec);
        }
        let members = PassMembers {
            alive,
            ..Default::default()
        };
        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        let placements: usize = plan.decisions.iter().map(|d| d.placements.len()).sum();
        assert!(
            placements <= crate::meat::types::MAX_PASS_PLACEMENTS,
            "{placements} placements"
        );
        assert_eq!(plan.decisions.len(), 131);
        assert_eq!(plan.deferred, 9);
    }
}

#[cfg(test)]
mod audit_stale_endpoints {
    use super::*;
    use crate::config::Replicas;
    use crate::council::types::DesiredState;
    use crate::meat::AppId;
    use crate::reporting::types::*;
    use std::time::{Instant, SystemTime};
    fn app_spec(cpu_request: u64, replicas: u32) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = Replicas::Fixed(replicas);
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu_request,
            limit: cpu_request,
        });
        spec
    }
    #[test]
    fn stale_reports_must_not_publish_healthy_endpoints() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        let mut spec = app_spec(100, 1);
        spec.port = Some(8080);
        desired.apps.insert(app, spec);
        let id = NodeId::new("n1");
        let members = vec![MembershipSnapshot {
            node_id: id.clone(),
            address: "10.1.1.1:9116".parse().unwrap(),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: std::collections::BTreeMap::new().into(),
            first_seen: Instant::now(),
            resources: None,
        }];
        let mut reports = AggregatedState::default();
        reports.stale_nodes.insert(id.clone());
        reports.reports.insert(
            id.clone(),
            StateReport {
                has_buildah: false,
                node_id: id,
                timestamp: SystemTime::now(),
                cached_specs: vec![],
                rollouts: Vec::new(),
                resource_usage: ResourceUsage::default(),
                event_log: vec![],
                running_apps: vec![RunningApp {
                    execution: None,
                    app_name: "web".into(),
                    namespace: "default".into(),
                    instance_id: 0,
                    image: "x:1".into(),
                    port: Some(30000),
                    health_status: ReportHealthStatus::Healthy,
                    uptime: Duration::ZERO,
                    resource_usage: AppResourceUsage::default(),
                }],
                job_reservations: Default::default(),
                capacity_refusals: Vec::new(),
            },
        );
        let backends = |catalog: &crate::onion::catalog::EndpointCatalog| {
            catalog
                .services
                .values()
                .flat_map(|s| s.backends.clone())
                .collect::<Vec<_>>()
        };

        // A stale report publishes nothing, healthy or not.
        let catalog = build_endpoint_catalog(&members, &reports, &desired).unwrap();
        assert!(
            backends(&catalog).is_empty(),
            "a stale report must not publish its last backends"
        );

        // The committed catalogue still holds a healthy backend from when the
        // report was fresh.
        let mut fresh = reports.clone();
        fresh.stale_nodes.clear();
        desired.endpoint_catalog = build_endpoint_catalog(&members, &fresh, &desired)
            .unwrap()
            .into();
        assert_eq!(backends(&desired.endpoint_catalog).len(), 1);

        // Its payload is evicted but the node stays stale: withdrawn, not carried.
        let mut evicted = AggregatedState::default();
        evicted.stale_nodes.insert(NodeId::new("n1"));
        let catalog = build_endpoint_catalog(&members, &evicted, &desired).unwrap();
        assert!(
            backends(&catalog).is_empty(),
            "report eviction must not resurrect an expired backend"
        );

        // Within a new leader's first window (no report, not yet stale) the
        // committed backend is kept.
        let catalog =
            build_endpoint_catalog(&members, &AggregatedState::default(), &desired).unwrap();
        assert_eq!(backends(&catalog).len(), 1);
    }

    #[test]
    fn only_a_stale_planned_member_blocks_capacity_admission() {
        let member = |name: &str| MembershipSnapshot {
            node_id: NodeId::new(name),
            address: "10.1.1.1:9116".parse().unwrap(),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: std::collections::BTreeMap::new().into(),
            first_seen: Instant::now(),
            resources: None,
        };
        let members = vec![member("planned")];
        let mut reports = AggregatedState::default();
        let node = NodeId::new("planned");
        reports.receive_deadlines.insert(
            node.clone(),
            tokio::time::Instant::now() + Duration::from_secs(30),
        );
        reports.reports.insert(
            node.clone(),
            crate::reporting::types::StateReport {
                node_id: node,
                timestamp: std::time::SystemTime::UNIX_EPOCH,
                running_apps: vec![],
                cached_specs: vec![],
                rollouts: Vec::new(),
                resource_usage: crate::reporting::types::ResourceUsage {
                    cpu_total_millicores: 1000,
                    ..Default::default()
                },
                event_log: vec![],
                has_buildah: false,
                job_reservations: Default::default(),
                capacity_refusals: Vec::new(),
            },
        );
        assert!(!has_stale_member(&members, &reports));
        reports.stale_nodes.insert(NodeId::new("retired"));
        assert!(!has_stale_member(&members, &reports));
        reports.stale_nodes.insert(NodeId::new("planned"));
        assert!(has_stale_member(&members, &reports));
    }
}

#[cfg(test)]
mod audit_pending_reservations {
    use super::*;
    use crate::config::Replicas;
    use crate::council::types::DesiredState;
    use crate::meat::quota::QuotaLedger;
    use crate::meat::{cluster_state::SchedulerNodeState, types::AppId};
    fn sched_node(name: &str, cpu: u64, labels: BTreeMap<String, String>) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, 8 * 1024 * 1024 * 1024, 0),
            allocated: Resources::default(),
            labels: labels.into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: Default::default(),
        }
    }
    fn app_spec(cpu_request: u64, replicas: u32) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = Replicas::Fixed(replicas);
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu_request,
            limit: cpu_request,
        });
        spec
    }
    #[test]
    fn pending_placements_must_reserve_capacity_across_ticks() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("solo", 1000, BTreeMap::new()));
        let old_report = cache.clone();
        let alive = HashSet::from([NodeId::new("solo")]);
        let a = AppId::new("a", "default");
        let b = AppId::new("b", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(a.clone(), app_spec(600, 1));
        desired.apps.insert(b.clone(), app_spec(600, 1));
        let first = plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(first.len(), 1);
        for decision in first {
            desired
                .scheduling
                .insert(decision.app_id, decision.placements);
        }
        let second = plan_scheduling_pass(
            &mut old_report.clone(),
            &desired,
            &alive,
            &mut QuotaLedger::default(),
        );
        eprintln!("second pass with same report: {second:?}");
        assert!(
            second.iter().all(|d| d.app_id != b),
            "second tick overbooks the same 1000m node with two 600m apps"
        );
    }
}

#[cfg(test)]
mod audit_daemon_self_reservation {
    use super::*;
    use crate::config::Replicas;
    use crate::council::types::DesiredState;
    use crate::meat::quota::QuotaLedger;
    use crate::meat::{cluster_state::SchedulerNodeState, types::AppId};
    fn sched_node(name: &str, cpu: u64, labels: BTreeMap<String, String>) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, 8 * 1024 * 1024 * 1024, 0),
            allocated: Resources::default(),
            labels: labels.into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: Default::default(),
        }
    }
    fn app_spec(cpu_request: u64, replicas: u32) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = Replicas::Fixed(replicas);
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu_request,
            limit: cpu_request,
        });
        spec
    }
    #[test]
    fn daemon_placement_must_not_evict_a_running_instance_for_its_own_reservation() {
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node("a", 1000, BTreeMap::new()));
        cache.set_node(sched_node("b", 1000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("a"), NodeId::new("b")]);
        let app = AppId::new("daemon", "default");
        let mut spec = app_spec(600, 1);
        spec.replicas = Replicas::DaemonSet;
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec);
        let first = plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert_eq!(first[0].placements.len(), 2);
        desired
            .scheduling
            .insert(app.clone(), first[0].placements.clone());
        // Node a has reported its started daemon; node b has not started/reported yet.
        let mut a = sched_node("a", 1000, BTreeMap::new());
        a.allocated = Resources::new(600, 0, 0);
        a.app_replicas.insert(app.clone(), 1);
        let mut fresh = ClusterStateCache::new();
        fresh.set_node(a);
        let ordinal = first[0]
            .placements
            .iter()
            .find(|placement| placement.node_id == NodeId::new("a"))
            .unwrap()
            .ordinal;
        fresh.record_reported_instance(&NodeId::new("a"), &app, ordinal, Resources::new(600, 0, 0));
        fresh.set_node(sched_node("b", 1000, BTreeMap::new()));
        let second =
            plan_scheduling_pass(&mut fresh, &desired, &alive, &mut QuotaLedger::default());
        eprintln!("daemon second pass: {second:?}");
        assert!(
            second.is_empty()
                || second[0]
                    .placements
                    .iter()
                    .any(|p| p.node_id == NodeId::new("a")),
            "running daemon was removed because it cannot fit a second copy"
        );
    }
}

/// Where #432's reconstructed reservations meet #433's daemon credit: a
/// daemon whose committed copies haven't been reported yet keeps every
/// placement, and its reconstructed footprint still blocks other apps.
#[cfg(test)]
mod reconstructed_daemon_reservations {
    use super::*;
    use crate::config::Replicas;
    use crate::council::types::DesiredState;
    use crate::meat::quota::QuotaLedger;
    use crate::meat::{cluster_state::SchedulerNodeState, types::AppId};

    fn empty_node(name: &str) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(1000, 8 * 1024 * 1024 * 1024, 0),
            allocated: Resources::default(),
            labels: BTreeMap::new().into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: Default::default(),
        }
    }

    fn requesting(cpu: u64, replicas: Replicas) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = replicas;
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu,
            limit: cpu,
        });
        spec
    }

    fn lagging_cache() -> ClusterStateCache {
        let mut cache = ClusterStateCache::new();
        cache.set_node(empty_node("a"));
        cache.set_node(empty_node("b"));
        cache
    }

    #[test]
    fn an_unreported_daemon_keeps_its_placements_and_its_room() {
        let alive = HashSet::from([NodeId::new("a"), NodeId::new("b")]);
        let daemon = AppId::new("agent", "default");
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(daemon.clone(), requesting(600, Replicas::DaemonSet));
        let first = plan_scheduling_pass(
            &mut lagging_cache(),
            &desired,
            &alive,
            &mut QuotaLedger::default(),
        );
        assert_eq!(first[0].placements.len(), 2);
        desired
            .scheduling
            .insert(daemon.clone(), first[0].placements.clone());
        desired
            .apps
            .insert(web.clone(), requesting(600, Replicas::Fixed(1)));

        // Neither node has reported the daemon yet.
        let mut cache = lagging_cache();
        let second =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());

        assert!(
            second.iter().all(|d| d.app_id != daemon),
            "the daemon was re-planned: {second:?}"
        );
        assert!(
            second.iter().all(|d| d.app_id != web),
            "web was placed into room the daemon holds: {second:?}"
        );
        for node in ["a", "b"] {
            let node = cache.get_node(&NodeId::new(node)).unwrap();
            assert_eq!(node.allocated.cpu_millicores, 600);
            assert_eq!(node.replicas_of(&daemon), 1);
        }
    }
}

#[cfg(test)]
mod audit_placement_revalidation {
    use super::*;
    use crate::config::Replicas;
    use crate::council::types::DesiredState;
    use crate::meat::quota::QuotaLedger;
    use crate::meat::{
        cluster_state::SchedulerNodeState,
        types::{AppId, Placement},
    };
    fn sched_node(name: &str, cpu: u64, labels: BTreeMap<String, String>) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, 8 * 1024 * 1024 * 1024, 0),
            allocated: Resources::default(),
            labels: labels.into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: Default::default(),
        }
    }
    fn app_spec(cpu_request: u64, replicas: u32) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = Replicas::Fixed(replicas);
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu_request,
            limit: cpu_request,
        });
        spec
    }
    #[test]
    fn resource_increase_must_be_readmitted() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), app_spec(2000, 1));
        desired.scheduling.insert(
            app.clone(),
            vec![Placement {
                node_id: NodeId::new("small"),
                resources: Resources::new(600, 0, 0),
                ordinal: 0,
            }],
        );
        let mut cache = ClusterStateCache::new();
        let mut small = sched_node("small", 1000, BTreeMap::new());
        small.allocated = Resources::new(600, 0, 0);
        cache.set_node(small);
        cache.set_node(sched_node("large", 4000, BTreeMap::new()));
        let alive = HashSet::from([NodeId::new("small"), NodeId::new("large")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        eprintln!("updated spec decisions: {decisions:?}");
        assert!(
            !decisions.is_empty(),
            "2000m app remains converged on a 1000m node with old 600m placement"
        );
    }

    #[test]
    fn changed_required_labels_must_move_a_placement() {
        let app = AppId::new("web", "default");
        let spec: AppSpec =
            toml::from_str("image='x:1'\n[placement]\nrequired=['zone=west']").unwrap();
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec);
        desired.scheduling.insert(
            app.clone(),
            vec![Placement {
                node_id: NodeId::new("east"),
                resources: Resources::default(),
                ordinal: 0,
            }],
        );
        let mut cache = ClusterStateCache::new();
        cache.set_node(sched_node(
            "east",
            1000,
            BTreeMap::from([("zone".into(), "east".into())]),
        ));
        cache.set_node(sched_node(
            "west",
            1000,
            BTreeMap::from([("zone".into(), "west".into())]),
        ));
        let alive = HashSet::from([NodeId::new("east"), NodeId::new("west")]);
        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
        assert!(
            !decisions.is_empty(),
            "a new hard placement constraint is ignored"
        );
    }
    #[test]
    fn audit_changed_daemon_request_keeps_old_running_capacity_reserved() {
        let app = AppId::new("a-daemon", "default");
        let other = AppId::new("z-other", "default");
        let mut desired = DesiredState::default();
        let mut spec = app_spec(2000, 1);
        spec.replicas = Replicas::DaemonSet;
        desired.apps.insert(app.clone(), spec);
        desired.apps.insert(other.clone(), app_spec(1000, 1));
        // AppSpec removed the old assignment, but its 600m execution has not
        // stopped yet. It cannot pay for a newly admitted 2000m assignment.
        let mut node = sched_node("solo", 3000, BTreeMap::new());
        node.allocated = Resources::new(600, 0, 0);
        node.app_replicas.insert(app.clone(), 1);
        let mut cache = ClusterStateCache::new();
        cache.set_node(node);
        let decisions = plan_scheduling_pass(
            &mut cache,
            &desired,
            &HashSet::from([NodeId::new("solo")]),
            &mut QuotaLedger::default(),
        );
        assert!(decisions.iter().any(|d| d.app_id == app));
        assert!(!decisions.iter().any(|d| d.app_id == other));
        assert_eq!(
            cache
                .get_node(&NodeId::new("solo"))
                .unwrap()
                .allocated
                .cpu_millicores,
            2600
        );
    }
}

/// #434 meets #423 and #433: a changed spec is revalidated where it runs.
/// A replica stays on its node when the node still admits it, so a resource
/// change rolls in place instead of retiring every replica at once; a
/// managed-volume app never leaves its home over resources; and only a
/// changed hard selector moves it.
#[cfg(test)]
mod revalidation_in_place {
    use super::*;
    use crate::config::Replicas;
    use crate::council::types::DesiredState;
    use crate::meat::quota::QuotaLedger;
    use crate::meat::{
        cluster_state::SchedulerNodeState,
        types::{AppId, Placement},
    };

    fn node(name: &str, cpu: u64, zone: &str) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, 8 * 1024 * 1024 * 1024, 0),
            allocated: Resources::default(),
            labels: BTreeMap::from([("zone".to_string(), zone.to_string())]).into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: Default::default(),
        }
    }

    fn requesting(cpu: u64, replicas: Replicas) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = replicas;
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu,
            limit: cpu,
        });
        spec
    }

    fn with_volume(mut spec: AppSpec) -> AppSpec {
        spec.volumes.push(crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: None,
            size: None,
            holds_devices: false,
        });
        spec
    }

    fn requiring(mut spec: AppSpec, zone: &str) -> AppSpec {
        let with_selector: AppSpec = toml::from_str(&format!(
            "image = 'x:1'\n[placement]\nrequired = ['zone={zone}']"
        ))
        .unwrap();
        spec.placement = with_selector.placement;
        spec
    }

    /// `home` runs one 600m replica of `app`; `busy` has more room left, so
    /// spread, the default, would pick it for anything placed afresh.
    fn running_on_home(app: &AppId, home_cpu: u64) -> ClusterStateCache {
        let mut home = node("home", home_cpu, "east");
        home.allocated = Resources::new(600, 0, 0);
        home.app_replicas.insert(app.clone(), 1);
        let mut busy = node("busy", 4000, "west");
        busy.allocated = Resources::new(2000, 0, 0);
        let mut cache = ClusterStateCache::new();
        cache.set_node(home);
        cache.set_node(busy);
        cache.record_reported_instance(&NodeId::new("home"), app, 0, Resources::new(600, 0, 0));
        cache
    }

    fn committed_on_home(desired: &mut DesiredState, app: &AppId) {
        desired.scheduling.insert(
            app.clone(),
            vec![Placement {
                node_id: NodeId::new("home"),
                resources: Resources::new(600, 0, 0),
                ordinal: 0,
            }],
        );
        desired
            .last_placed_nodes
            .insert(app.clone(), [(0, NodeId::new("home"))].into());
    }

    fn alive() -> HashSet<NodeId> {
        HashSet::from([NodeId::new("home"), NodeId::new("busy")])
    }

    fn placements_of(
        decisions: &[crate::meat::types::SchedulingDecision],
        app: &AppId,
    ) -> Vec<(String, u64)> {
        decisions
            .iter()
            .find(|d| &d.app_id == app)
            .map(|d| {
                d.placements
                    .iter()
                    .map(|p| (p.node_id.0.clone(), p.resources.cpu_millicores))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn assert_reported_footprint(
        reported_cpu: u32,
        ordinal: u32,
        extra_cpu: u64,
        should_place: bool,
    ) {
        let mut desired = DesiredState::default();
        let name = "existing-app";
        let app = AppId::new(name, "default");
        desired
            .apps
            .insert(app.clone(), requesting(500, Replicas::Fixed(1)));
        desired.scheduling.insert(
            app,
            vec![Placement {
                node_id: NodeId::new("home"),
                resources: Resources::new(500, 0, 0),
                ordinal: 0,
            }],
        );
        let extra = AppId::new("z-extra", "default");
        desired
            .apps
            .insert(extra.clone(), requesting(extra_cpu, Replicas::Fixed(1)));
        let member = MembershipSnapshot {
            node_id: NodeId::new("home"),
            address: "127.0.0.1:9117".parse().unwrap(),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: std::collections::BTreeMap::new().into(),
            first_seen: std::time::Instant::now(),
            resources: None,
        };
        let mut reports = AggregatedState::default();
        reports.receive_deadlines.insert(
            member.node_id.clone(),
            tokio::time::Instant::now() + Duration::from_secs(30),
        );
        reports.readiness.insert(
            member.node_id.clone(),
            crate::reporting::types::NodeReadinessReport {
                node_id: member.node_id.clone(),
                evidence: crate::bun::readiness::NodeReadinessEvidence {
                    ready: true,
                    observed_at_unix_ms: 0,
                    subsystems: Vec::new(),
                },
            },
        );
        reports.capabilities.insert(
            member.node_id.clone(),
            crate::reporting::types::NodeCapabilityReport {
                node_id: member.node_id.clone(),
                capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
                egress_enforcement: Vec::new(),
                egress_degraded: false,
                egress_affected_workloads: Vec::new(),
            },
        );
        reports.reports.insert(
            member.node_id.clone(),
            crate::reporting::types::StateReport {
                node_id: member.node_id.clone(),
                timestamp: std::time::SystemTime::UNIX_EPOCH,
                has_buildah: false,
                cached_specs: Vec::new(),
                rollouts: Vec::new(),
                event_log: Vec::new(),
                resource_usage: crate::reporting::types::ResourceUsage {
                    cpu_total_millicores: 1000,
                    cpu_used_millicores: reported_cpu,
                    memory_total_mb: 8192,
                    ..Default::default()
                },
                running_apps: vec![crate::reporting::types::RunningApp {
                    execution: None,
                    app_name: name.into(),
                    namespace: "default".into(),
                    instance_id: ordinal,
                    image: "x:1".into(),
                    port: None,
                    health_status: crate::reporting::types::ReportHealthStatus::Healthy,
                    uptime: Duration::ZERO,
                    resource_usage: crate::reporting::types::AppResourceUsage {
                        cpu_millicores: reported_cpu,
                        memory_mb: 0,
                    },
                }],
                job_reservations: Default::default(),
                capacity_refusals: Vec::new(),
            },
        );
        let mut cache = build_cluster_cache(&[member], &reports);
        let decisions = plan_scheduling_pass(
            &mut cache,
            &desired,
            &HashSet::from([NodeId::new("home")]),
            &mut QuotaLedger::default(),
        );
        assert_eq!(
            !placements_of(&decisions, &extra).is_empty(),
            should_place,
            "reported={reported_cpu},ordinal={ordinal}: {decisions:?}"
        );
    }

    #[test]
    fn ordinary_app_partial_request_cannot_credit_the_full_placement() {
        assert_reported_footprint(250, 0, 600, false);
    }

    #[test]
    fn ordinary_app_other_ordinal_cannot_credit_the_committed_instance() {
        assert_reported_footprint(500, 1, 500, false);
    }

    #[test]
    fn ordinary_app_exact_complete_report_is_counted_once() {
        assert_reported_footprint(500, 0, 500, true);
    }

    #[test]
    fn a_resource_change_that_still_fits_keeps_the_replica_on_its_node() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(app.clone(), requesting(900, Replicas::Fixed(1)));
        committed_on_home(&mut desired, &app);
        let mut cache = running_on_home(&app, 1000);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive(), &mut QuotaLedger::default());

        assert_eq!(placements_of(&decisions, &app), [("home".to_string(), 900)]);
        let home = cache.get_node(&NodeId::new("home")).unwrap();
        assert_eq!(home.allocated.cpu_millicores, 900);
        assert_eq!(home.replicas_of(&app), 1);
    }

    #[test]
    fn a_resource_increase_that_no_longer_fits_moves_a_stateless_replica() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(app.clone(), requesting(1500, Replicas::Fixed(1)));
        committed_on_home(&mut desired, &app);
        let mut cache = running_on_home(&app, 1000);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive(), &mut QuotaLedger::default());

        assert_eq!(
            placements_of(&decisions, &app),
            [("busy".to_string(), 1500)]
        );
    }

    #[test]
    fn a_volume_apps_resource_change_never_moves_it_off_its_home() {
        let app = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(
            app.clone(),
            with_volume(requesting(1500, Replicas::Fixed(1))),
        );
        committed_on_home(&mut desired, &app);

        // Too big for home, and home restarting: neither moves it.
        for alive in [alive(), HashSet::from([NodeId::new("busy")])] {
            let mut cache = running_on_home(&app, 1000);
            let decisions =
                plan_scheduling_pass(&mut cache, &desired, &alive, &mut QuotaLedger::default());
            assert_eq!(
                placements_of(&decisions, &app),
                [("home".to_string(), 1500)]
            );
        }
    }

    /// #3457: its data is on `home`, whatever the app now requires.
    #[test]
    fn a_changed_hard_selector_leaves_a_running_volume_app_on_its_home() {
        let app = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(
            app.clone(),
            requiring(with_volume(requesting(600, Replicas::Fixed(1))), "west"),
        );
        committed_on_home(&mut desired, &app);
        let mut cache = running_on_home(&app, 1000);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive(), &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    #[test]
    fn a_hard_selector_the_node_still_matches_moves_nothing() {
        let app = AppId::new("db", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(
            app.clone(),
            requiring(with_volume(requesting(600, Replicas::Fixed(1))), "east"),
        );
        committed_on_home(&mut desired, &app);
        let mut cache = running_on_home(&app, 1000);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive(), &mut QuotaLedger::default());

        assert!(decisions.is_empty(), "{decisions:?}");
    }

    #[test]
    fn a_daemon_resource_change_credits_the_copy_it_replaces() {
        let app = AppId::new("agent", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(app.clone(), requesting(900, Replicas::DaemonSet));
        committed_on_home(&mut desired, &app);
        let mut cache = ClusterStateCache::new();
        let mut home = node("home", 1000, "east");
        home.allocated = Resources::new(600, 0, 0);
        home.app_replicas.insert(app.clone(), 1);
        cache.set_node(home);
        cache.record_reported_instance(&NodeId::new("home"), &app, 0, Resources::new(600, 0, 0));

        let decisions = plan_scheduling_pass(
            &mut cache,
            &desired,
            &HashSet::from([NodeId::new("home")]),
            &mut QuotaLedger::default(),
        );

        assert_eq!(placements_of(&decisions, &app), [("home".to_string(), 900)]);
        let home = cache.get_node(&NodeId::new("home")).unwrap();
        assert_eq!(home.allocated.cpu_millicores, 900);
    }

    /// #432's reconstruction meets the revalidation: home hasn't reported
    /// the replica yet, so its old footprint is reconstructed, credited and
    /// replaced by the new one, not stacked on top of it.
    #[test]
    fn an_unreported_replica_is_revalidated_against_its_reconstructed_footprint() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(app.clone(), requesting(900, Replicas::Fixed(1)));
        committed_on_home(&mut desired, &app);
        let mut cache = ClusterStateCache::new();
        cache.set_node(node("home", 1000, "east"));
        let mut busy = node("busy", 4000, "west");
        busy.allocated = Resources::new(2000, 0, 0);
        cache.set_node(busy);

        let decisions =
            plan_scheduling_pass(&mut cache, &desired, &alive(), &mut QuotaLedger::default());

        assert_eq!(placements_of(&decisions, &app), [("home".to_string(), 900)]);
        let home = cache.get_node(&NodeId::new("home")).unwrap();
        assert_eq!(home.allocated.cpu_millicores, 900);
    }
}

/// #702: stale-but-alive nodes hold their placements for a grace, then lose
/// them (D28); short capacity places what fits and says why (D29).
#[cfg(test)]
mod scheduler_policy {
    use super::*;
    use crate::council::types::DesiredState;
    use crate::meat::quota::QuotaLedger;
    use crate::meat::types::{AppId, Placement, UnplacedReason, Unschedulable};
    use tokio::time::Instant;

    const GRACE: Duration = Duration::from_secs(300);

    fn node(name: &str, cpu: u64) -> SchedulerNodeState {
        SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: Resources::new(cpu, 8 * 1024 * 1024 * 1024, 0),
            allocated: Resources::default(),
            labels: BTreeMap::new().into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 86400,
            cached_images: Default::default(),
        }
    }

    fn requesting(cpu: u64, replicas: Replicas) -> AppSpec {
        let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
        spec.replicas = replicas;
        spec.cpu = Some(crate::config::types::ResourceRange {
            request: cpu,
            limit: cpu,
        });
        spec
    }

    fn placed_on(spec: &AppSpec, names: &[&str]) -> Vec<Placement> {
        names
            .iter()
            .zip(0..)
            .map(|(name, ordinal)| Placement {
                node_id: NodeId::new(*name),
                resources: scheduler_resources(spec),
                ordinal,
            })
            .collect()
    }

    fn nodes_of(decision: &crate::meat::types::SchedulingDecision) -> Vec<&str> {
        decision
            .placements
            .iter()
            .map(|p| p.node_id.0.as_str())
            .collect()
    }

    fn names(nodes: &[&str]) -> HashSet<NodeId> {
        nodes.iter().map(|name| NodeId::new(*name)).collect()
    }

    /// The reports of a cluster where `stale` went stale `ago`: the others
    /// report fresh.
    fn stale_for(stale: &str, ago: Duration) -> AggregatedState {
        let mut reports = AggregatedState::default();
        reports.stale_nodes.insert(NodeId::new(stale));
        reports
            .stale_since
            .insert(NodeId::new(stale), Instant::now().checked_sub(ago).unwrap());
        reports
    }

    /// n1 and n2 report; n3 is alive in gossip but its reports went stale
    /// `ago`, so the scheduler has no cache entry for it.
    fn pass_with_n3_stale_for(
        desired: &DesiredState,
        ago: Duration,
    ) -> (PassPlan, ClusterStateCache) {
        let alive = names(&["n1", "n2", "n3"]);
        let members = PassMembers {
            lapsed: lapsed_nodes(&alive, &stale_for("n3", ago), GRACE),
            alive,
            ..Default::default()
        };
        let mut cache = ClusterStateCache::new();
        cache.set_node(node("n1", 4000));
        cache.set_node(node("n2", 4000));
        let plan = plan_pass(
            &mut cache,
            desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        (plan, cache)
    }

    fn three_replicas_on_three_nodes() -> (DesiredState, AppId) {
        let app = AppId::new("web", "default");
        let spec = requesting(100, Replicas::Fixed(3));
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_on(&spec, &["n1", "n2", "n3"]));
        desired.apps.insert(app.clone(), spec);
        (desired, app)
    }

    /// D28, #423: a node whose report worker wedged may still be serving.
    /// Within the grace its replicas stay put, so a stalled reporter never
    /// duplicates a replica.
    #[test]
    fn a_stale_node_holds_its_replicas_within_the_grace() {
        let (desired, _) = three_replicas_on_three_nodes();

        let (plan, _) = pass_with_n3_stale_for(&desired, Duration::from_secs(60));

        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
    }

    /// D28: once the grace runs out, availability wins: the stale node's
    /// replica moves, under its ordinal, and the others stay.
    #[test]
    fn a_stale_node_loses_its_replicas_after_the_grace() {
        let (desired, app) = three_replicas_on_three_nodes();

        let (plan, _) = pass_with_n3_stale_for(&desired, GRACE + Duration::from_secs(1));

        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        let decision = &plan.decisions[0];
        assert_eq!(decision.app_id, app);
        let nodes = nodes_of(decision);
        assert_eq!(nodes[..2], ["n1", "n2"], "{nodes:?}");
        assert!(["n1", "n2"].contains(&nodes[2]), "{nodes:?}");
        assert_eq!(decision.placements[2].ordinal, 2);
    }

    /// D28: a daemon set's copy on a stale node used to be dropped at once
    /// while fixed replicas held for good. Both now hold for the grace and
    /// then go.
    #[test]
    fn a_daemon_on_a_stale_node_is_held_then_dropped_like_fixed_replicas() {
        let app = AppId::new("agent", "system");
        let spec = requesting(100, Replicas::DaemonSet);
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_on(&spec, &["n1", "n2", "n3"]));
        desired.apps.insert(app.clone(), spec);

        let (plan, _) = pass_with_n3_stale_for(&desired, Duration::from_secs(60));
        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);

        let (plan, _) = pass_with_n3_stale_for(&desired, GRACE + Duration::from_secs(1));
        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        let mut nodes = nodes_of(&plan.decisions[0]);
        nodes.sort_unstable();
        assert_eq!(nodes, ["n1", "n2"]);
        assert!(plan.unschedulable.is_empty(), "{:?}", plan.unschedulable);
    }

    /// D28: a new leader has heard nothing from anyone. A node that hasn't
    /// reported to it is measured from when it started listening, so the
    /// node keeps its replicas for the grace even though it went stale in
    /// the leader's eyes at once.
    #[test]
    fn a_node_never_heard_by_a_new_leader_holds_its_replicas() {
        let (desired, _) = three_replicas_on_three_nodes();
        // The aggregator lists a member it never heard from as stale one
        // window after the leader started listening.
        let reports = stale_for("n3", Duration::from_secs(1));
        assert!(!reports.reports.contains_key(&NodeId::new("n3")));
        let alive = names(&["n1", "n2", "n3"]);
        assert!(lapsed_nodes(&alive, &reports, GRACE).is_empty());

        let (plan, _) = pass_with_n3_stale_for(&desired, Duration::from_secs(1));
        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
    }

    #[test]
    fn only_alive_nodes_stale_past_the_grace_have_lapsed() {
        let mut reports = stale_for("lapsed", GRACE + Duration::from_secs(5));
        reports.stale_nodes.insert(NodeId::new("recent"));
        reports.stale_since.insert(
            NodeId::new("recent"),
            Instant::now().checked_sub(Duration::from_secs(5)).unwrap(),
        );
        // Stale with no time recorded: hold rather than guess.
        reports.stale_nodes.insert(NodeId::new("unknown"));
        reports.stale_nodes.insert(NodeId::new("departed"));
        reports.stale_since.insert(
            NodeId::new("departed"),
            Instant::now().checked_sub(GRACE * 2).unwrap(),
        );
        let alive = names(&["lapsed", "recent", "unknown", "fresh"]);

        assert_eq!(lapsed_nodes(&alive, &reports, GRACE), names(&["lapsed"]));
    }

    /// #692's node-by-node rollout waits on the node rolling. A stale node
    /// can't finish its step (#1776), so it held every later node on the
    /// previous spec for as long as its reports stayed away. Once the grace
    /// moves its replica, its step ends and the rollout carries on.
    #[test]
    fn a_rollout_waiting_on_a_stale_node_moves_on_after_the_grace() {
        use crate::cluster::rollout::{
            NodeProgress, NodeShare, Release, plan_advance, plan_release,
        };

        let app = AppId::new("web", "default");
        let previous = requesting(100, Replicas::Fixed(3));
        let mut current = previous.clone();
        current.image = Some("x:2".to_string());
        let mut desired = DesiredState::default();
        // "n0" sorts first, so the rollout reaches it first.
        desired
            .scheduling
            .insert(app.clone(), placed_on(&current, &["n0", "n1", "n2"]));
        desired.apps.insert(app.clone(), current.clone());
        desired
            .rollouts
            .entry(app.clone())
            .or_default()
            .release(&previous);
        let on_previous = NodeShare::Converged {
            fingerprint: crate::meat::deploy_types::rollout_fingerprint(&previous),
            healthy: true,
        };
        // The leader's tick, with `stale` silent and the rest healthy on
        // the previous spec; then what each node is handed.
        let released = |desired: &mut DesiredState, stale: &[&str], now: u64| -> Vec<String> {
            let mut progress = BTreeMap::new();
            let mut shares = BTreeMap::new();
            for placement in &desired.scheduling[&app] {
                let reported = !stale.contains(&placement.node_id.0.as_str());
                let share = if reported {
                    on_previous.clone()
                } else {
                    NodeShare::Unsettled
                };
                shares.insert(placement.node_id.clone(), share.clone());
                progress.insert(
                    placement.node_id.clone(),
                    NodeProgress {
                        placed: 1,
                        share,
                        healthy: u32::from(reported),
                        reported,
                        leaving: false,
                        heard_since_carried: true,
                    },
                );
            }
            let rollouts = desired.rollouts.get(&app).cloned();
            if let Some(advance) = plan_advance(&app, &current, rollouts.as_ref(), &progress, now) {
                desired
                    .rollouts
                    .get_mut(&app)
                    .unwrap()
                    .advance(
                        &advance,
                        &crate::meat::deploy_types::rollout_fingerprint(&current),
                    )
                    .unwrap();
            }
            plan_release(&current, desired.rollouts.get(&app), &shares)
                .into_iter()
                .filter(|(_, release)| matches!(release, Release::Desired))
                .map(|(node, _)| node.0)
                .collect()
        };
        assert_eq!(released(&mut desired, &[], 1), ["n0"], "n0 rolls first");
        assert_eq!(
            released(&mut desired, &["n0"], 2),
            ["n0"],
            "the rollout waits on n0"
        );

        let alive = names(&["n0", "n1", "n2"]);
        let members = PassMembers {
            lapsed: lapsed_nodes(
                &alive,
                &stale_for("n0", GRACE + Duration::from_secs(1)),
                GRACE,
            ),
            alive,
            ..Default::default()
        };
        let mut cache = ClusterStateCache::new();
        cache.set_node(node("n1", 4000));
        cache.set_node(node("n2", 4000));
        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        let decision = plan.decisions.into_iter().next().unwrap();
        assert!(!nodes_of(&decision).contains(&"n0"));
        desired.scheduling.insert(app.clone(), decision.placements);

        assert_eq!(
            released(&mut desired, &["n0"], 3),
            ["n1"],
            "the rollout carries on"
        );
    }

    /// D29: three replicas, room for two. Both are placed, and the pass says
    /// why the third isn't.
    #[test]
    fn short_capacity_places_the_replicas_that_fit() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(app.clone(), requesting(600, Replicas::Fixed(3)));
        let mut cache = ClusterStateCache::new();
        cache.set_node(node("n1", 1000));
        cache.set_node(node("n2", 1000));
        let members = PassMembers {
            alive: names(&["n1", "n2"]),
            ..Default::default()
        };

        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert_eq!(plan.decisions.len(), 1, "{:?}", plan.decisions);
        let mut nodes = nodes_of(&plan.decisions[0]);
        nodes.sort_unstable();
        assert_eq!(nodes, ["n1", "n2"]);
        assert_eq!(
            plan.unschedulable.get(&app),
            Some(&Unschedulable {
                placed: 2,
                wanted: 3,
                reason: UnplacedReason::NoRoom,
            })
        );
        // What was placed stays reserved for the apps planned after it.
        for name in ["n1", "n2"] {
            let node = cache.get_node(&NodeId::new(name)).unwrap();
            assert_eq!(node.allocated.cpu_millicores, 600);
        }
    }

    /// A short app with nothing new to place commits nothing: rewriting the
    /// same placements every tick would only grow the Raft log.
    #[test]
    fn a_short_app_commits_nothing_while_nothing_changes() {
        let app = AppId::new("web", "default");
        let spec = requesting(600, Replicas::Fixed(3));
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_on(&spec, &["n1", "n2"]));
        desired.apps.insert(app.clone(), spec);
        let mut cache = ClusterStateCache::new();
        cache.set_node(node("n1", 1000));
        cache.set_node(node("n2", 1000));
        let members = PassMembers {
            alive: names(&["n1", "n2"]),
            ..Default::default()
        };

        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
        assert_eq!(plan.unschedulable[&app].placed, 2);
    }

    #[test]
    fn unschedulable_reason_is_recorded_and_cleared() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(app.clone(), requesting(600, Replicas::Fixed(3)));
        let short_cluster = || {
            let mut cache = ClusterStateCache::new();
            cache.set_node(node("n1", 1000));
            cache.set_node(node("n2", 1000));
            cache
        };
        let mut members = PassMembers {
            alive: names(&["n1", "n2"]),
            ..Default::default()
        };

        let first = plan_pass(
            &mut short_cluster(),
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        let Some(RaftRequest::Unschedulable { apps }) =
            unschedulable_update(&desired.unschedulable, &first.unschedulable)
        else {
            panic!("the first short pass records the app");
        };
        assert_eq!(apps, [(app.clone(), first.unschedulable[&app])]);
        desired.unschedulable = apps.into_iter().collect();
        desired
            .scheduling
            .insert(app.clone(), first.decisions[0].placements.clone());

        // Still short: nothing to write.
        let again = plan_pass(
            &mut short_cluster(),
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        assert_eq!(
            unschedulable_update(&desired.unschedulable, &again.unschedulable),
            None
        );

        // A third node joins: the last replica lands and the reason clears.
        let mut roomy = short_cluster();
        roomy.set_node(node("n3", 1000));
        members.alive.insert(NodeId::new("n3"));
        let cleared = plan_pass(
            &mut roomy,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        assert_eq!(cleared.decisions[0].placements.len(), 3);
        assert_eq!(
            unschedulable_update(&desired.unschedulable, &cleared.unschedulable),
            Some(RaftRequest::Unschedulable { apps: Vec::new() })
        );
    }

    #[test]
    fn cannot_place_is_logged_once_per_change() {
        let app = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired
            .apps
            .insert(app.clone(), requesting(600, Replicas::Fixed(3)));
        let short = |placed| Unschedulable {
            placed,
            wanted: 3,
            reason: UnplacedReason::NoRoom,
        };
        let recorded = |entries: &[(AppId, Unschedulable)]| -> HashMap<_, _> {
            entries.iter().cloned().collect()
        };
        let planned = |entries: &[(AppId, Unschedulable)]| -> BTreeMap<_, _> {
            entries.iter().cloned().collect()
        };

        assert_eq!(
            shortfall_changes(
                &recorded(&[]),
                &planned(&[(app.clone(), short(2))]),
                &desired
            ),
            [ShortfallChange::Started(app.clone(), short(2))]
        );
        assert_eq!(
            shortfall_changes(
                &recorded(&[(app.clone(), short(2))]),
                &planned(&[(app.clone(), short(2))]),
                &desired
            ),
            [],
            "an unchanged shortfall says nothing"
        );
        assert_eq!(
            shortfall_changes(
                &recorded(&[(app.clone(), short(2))]),
                &planned(&[(app.clone(), short(1))]),
                &desired
            ),
            [ShortfallChange::Changed(app.clone(), short(1))]
        );
        assert_eq!(
            shortfall_changes(
                &recorded(&[(app.clone(), short(2))]),
                &planned(&[]),
                &desired
            ),
            [ShortfallChange::Cleared(app.clone())]
        );
        desired.apps.clear();
        assert_eq!(
            shortfall_changes(
                &recorded(&[(app.clone(), short(2))]),
                &planned(&[]),
                &desired
            ),
            [],
            "a deleted app isn't placed again, it's gone"
        );
    }

    /// D29 places what fits, but a replica that no longer holds and has
    /// nowhere else to go stays committed where it was: dropping it would
    /// retire a workload that may still be running, for no replacement. The
    /// self-upgrade revert test caught this: a lone node that briefly
    /// reported not ready while restarting lost its only workload.
    #[test]
    fn a_replica_with_nowhere_to_go_stays_where_it_was() {
        let app = AppId::new("rejoin", "default");
        let spec = requesting(100, Replicas::Fixed(2));
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_on(&spec, &["n1", "n2"]));
        desired.apps.insert(app.clone(), spec);
        let mut cache = ClusterStateCache::new();
        cache.set_node(node("n1", 150));
        let mut booting = node("n2", 4000);
        booting.ready = false;
        cache.set_node(booting);
        let members = PassMembers {
            alive: names(&["n1", "n2"]),
            ..Default::default()
        };

        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert!(plan.decisions.is_empty(), "{:?}", plan.decisions);
        assert_eq!(
            plan.unschedulable.get(&app),
            Some(&Unschedulable {
                placed: 1,
                wanted: 2,
                reason: UnplacedReason::NoRoom,
            })
        );
    }

    /// Two replicas died with their node and only one fits elsewhere. The
    /// one left behind stays recorded there without being committed again
    /// every pass, and moves as soon as a node has room.
    #[test]
    fn a_replica_left_on_a_dead_node_moves_once_there_is_room() {
        let app = AppId::new("web", "default");
        let spec = requesting(100, Replicas::Fixed(2));
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_on(&spec, &["n2", "n2"]));
        desired.apps.insert(app.clone(), spec);
        let plan = |desired: &DesiredState, alive: &[&str]| {
            let mut cache = ClusterStateCache::new();
            for name in alive {
                cache.set_node(node(name, 150));
            }
            let members = PassMembers {
                alive: names(alive),
                ..Default::default()
            };
            plan_pass(
                &mut cache,
                desired,
                &members,
                &mut QuotaLedger::default(),
                false,
            )
            .decisions
        };

        let first = plan(&desired, &["n1"]);
        assert_eq!(first.len(), 1);
        let mut nodes = nodes_of(&first[0]);
        nodes.sort_unstable();
        assert_eq!(nodes, ["n1", "n2"]);
        desired
            .scheduling
            .insert(app.clone(), first[0].placements.clone());

        // Nothing changes until there's room, so nothing is written.
        assert!(plan(&desired, &["n1"]).is_empty());

        let roomy = plan(&desired, &["n1", "n3"]);
        assert_eq!(roomy.len(), 1);
        let mut nodes = nodes_of(&roomy[0]);
        nodes.sort_unstable();
        assert_eq!(nodes, ["n1", "n3"]);
    }

    /// A pass is held back only for a placement it adds on a node that has
    /// left. Refusing the replica that stays recorded on its dead node as
    /// well stopped every app's placements for as long as it had nowhere to go.
    #[test]
    fn only_a_placement_added_on_a_departed_node_holds_a_pass_back() {
        use crate::meat::types::SchedulingDecision;

        let app = AppId::new("web", "default");
        let other = AppId::new("api", "default");
        let spec = requesting(100, Replicas::Fixed(2));
        let bigger = requesting(200, Replicas::Fixed(2));
        let live = names(&["n1", "n3"]);
        // Replicas 0 and 1 ran on n2, which has died.
        let committed = HashMap::from([(app.clone(), placed_on(&spec, &["n2", "n2"]))]);
        let decide = |app: &AppId, spec: &AppSpec, nodes: &[&str]| SchedulingDecision {
            app_id: app.clone(),
            placements: placed_on(spec, nodes),
        };
        let held_back = |decisions: &[SchedulingDecision]| {
            added_on_a_node_that_left(decisions, &committed, &live)
                .map(|(app, p)| (app.clone(), p.node_id.0.clone(), p.ordinal))
        };

        // Replica 0 moves and replica 1 stays behind, with or without a resize.
        assert_eq!(held_back(&[decide(&app, &spec, &["n1", "n2"])]), None);
        assert_eq!(held_back(&[decide(&app, &bigger, &["n1", "n2"])]), None);
        // Replica 2 is new there, and so is another app's replica 0.
        assert_eq!(
            held_back(&[decide(&app, &spec, &["n1", "n2", "n2"])]),
            Some((app.clone(), "n2".to_string(), 2))
        );
        assert_eq!(
            held_back(&[
                decide(&app, &spec, &["n1", "n2"]),
                decide(&other, &spec, &["n3", "n2"]),
            ]),
            Some((other.clone(), "n2".to_string(), 1))
        );
        assert_eq!(held_back(&[decide(&other, &spec, &["n1", "n3"])]), None);
    }

    /// #702: a node stopped allowing an exec app's binary. It would refuse
    /// to start it again, so the placement moves.
    #[test]
    fn an_exec_app_moves_off_a_node_that_no_longer_allows_its_binary() {
        let app = AppId::new("tool", "default");
        let spec: AppSpec = toml::from_str(r#"exec = "/usr/bin/python3""#).unwrap();
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_on(&spec, &["n1"]));
        desired.apps.insert(app.clone(), spec);
        let allowing = |name: &str, binary: &str| {
            let mut node = node(name, 4000);
            node.capabilities.process = crate::meat::cluster_state::ProcessWorkloadCapability {
                enabled: true,
                allowed_binaries: vec![binary.into()],
            };
            node
        };
        let mut cache = ClusterStateCache::new();
        cache.set_node(allowing("n1", "/usr/bin/ruby"));
        cache.set_node(allowing("n2", "/usr/bin/python3"));
        let members = PassMembers {
            alive: names(&["n1", "n2"]),
            ..Default::default()
        };

        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert_eq!(nodes_of(&plan.decisions[0]), ["n2"]);
    }

    /// #914: an image app needs a container runtime. With a process-only
    /// node and a runc node, it lands on the runc node; with only the
    /// process node, it's unschedulable and says why, rather than placed
    /// where the node would refuse it.
    #[test]
    fn an_image_app_is_never_placed_on_a_process_only_node() {
        let app = AppId::new("web", "default");
        let spec = requesting(100, Replicas::Fixed(1));
        let mut desired = DesiredState::default();
        desired.apps.insert(app.clone(), spec);
        let process_only = || {
            let mut node = node("process", 4000);
            node.capabilities.containers = false;
            node
        };

        let mut cache = ClusterStateCache::new();
        cache.set_node(process_only());
        cache.set_node(node("runc", 4000));
        let members = PassMembers {
            alive: names(&["process", "runc"]),
            ..Default::default()
        };
        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        assert_eq!(nodes_of(&plan.decisions[0]), ["runc"]);

        let mut cache = ClusterStateCache::new();
        cache.set_node(process_only());
        let members = PassMembers {
            alive: names(&["process"]),
            ..Default::default()
        };
        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );
        assert!(
            plan.decisions
                .iter()
                .all(|decision| decision.placements.is_empty()),
            "{:?}",
            plan.decisions
        );
        assert_eq!(
            plan.unschedulable.get(&app),
            Some(&Unschedulable {
                placed: 0,
                wanted: 1,
                reason: UnplacedReason::NoContainerRuntime,
            })
        );
    }

    /// A node that runs `script` host apps as well as containers.
    fn host_node(name: &str) -> SchedulerNodeState {
        let mut node = node(name, 4000);
        node.capabilities.process = crate::meat::cluster_state::ProcessWorkloadCapability {
            enabled: true,
            allowed_binaries: vec!["/bin/sh".into()],
        };
        node
    }

    fn host_app(port: u16, replicas: u32) -> AppSpec {
        let mut spec: AppSpec =
            toml::from_str(&format!("script = \"serve\"\nport = {port}")).unwrap();
        spec.replicas = Replicas::Fixed(replicas);
        spec
    }

    /// #2611: a host app on three nodes loses one. Its replica can't go to
    /// either survivor, which each listen on its port already, so it stays
    /// pending with the reason, and the survivors keep theirs.
    #[test]
    fn a_host_apps_lost_replica_waits_rather_than_stack_on_a_survivor() {
        let app = AppId::new("web", "default");
        let spec = host_app(8080, 3);
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(app.clone(), placed_on(&spec, &["n1", "n2", "n3"]));
        desired.apps.insert(app.clone(), spec);
        let mut cache = ClusterStateCache::new();
        cache.set_node(host_node("n1"));
        cache.set_node(host_node("n2"));
        let members = PassMembers {
            alive: names(&["n1", "n2"]),
            ..Default::default()
        };

        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        assert_eq!(
            plan.unschedulable.get(&app),
            Some(&Unschedulable {
                placed: 2,
                wanted: 3,
                reason: UnplacedReason::HostPortTaken,
            })
        );
        for decision in &plan.decisions {
            let mut nodes = nodes_of(decision);
            nodes.sort_unstable();
            nodes.dedup();
            assert_eq!(
                nodes.len(),
                decision.placements.len(),
                "{:?}",
                decision.placements
            );
        }
    }

    /// #2611: a host app committed on a node holds its port there for the
    /// next pass, before the node has reported it running. A new host app
    /// on the same port goes to the other node, and one more replica of it
    /// has nowhere to go.
    #[test]
    fn a_committed_host_app_holds_its_port_against_a_new_one() {
        let queue = AppId::new("queue", "default");
        let queue_spec = host_app(6379, 1);
        let cache_app = AppId::new("cache", "default");
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(queue.clone(), placed_on(&queue_spec, &["n1"]));
        desired.apps.insert(queue.clone(), queue_spec);
        desired.apps.insert(cache_app.clone(), host_app(6379, 2));
        let mut cache = ClusterStateCache::new();
        cache.set_node(host_node("n1"));
        cache.set_node(host_node("n2"));
        let members = PassMembers {
            alive: names(&["n1", "n2"]),
            ..Default::default()
        };

        let plan = plan_pass(
            &mut cache,
            &desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        );

        let placed = plan
            .decisions
            .iter()
            .find(|decision| decision.app_id == cache_app)
            .expect("cache is placed");
        assert_eq!(nodes_of(placed), ["n2"]);
        assert_eq!(
            plan.unschedulable.get(&cache_app),
            Some(&Unschedulable {
                placed: 1,
                wanted: 2,
                reason: UnplacedReason::HostPortTaken,
            })
        );
    }

    /// Plan one pass over host nodes `nodes`, all alive, with `reported`
    /// (node, app, port) instances already holding ports there.
    fn host_pass(
        desired: &DesiredState,
        nodes: &[&str],
        reported: &[(&str, &AppId, u16)],
    ) -> PassPlan {
        let mut cache = ClusterStateCache::new();
        for name in nodes {
            cache.set_node(host_node(name));
        }
        for (node, app, port) in reported {
            cache.record_reported_port(&NodeId::new(*node), app, *port);
        }
        let members = PassMembers {
            alive: names(nodes),
            ..Default::default()
        };
        plan_pass(
            &mut cache,
            desired,
            &members,
            &mut QuotaLedger::default(),
            false,
        )
    }

    fn decided<'a>(plan: &'a PassPlan, app: &AppId) -> Option<Vec<&'a str>> {
        plan.decisions
            .iter()
            .find(|decision| &decision.app_id == app)
            .map(nodes_of)
    }

    /// #2611 review: host app `cache` changes its port to the one `queue`
    /// already listens on, on the node they share. The node would refuse
    /// it for good, so its placement there no longer holds: it moves to a
    /// node with the port free, and `queue`, which holds the port, stays.
    #[test]
    fn a_host_app_moved_onto_another_apps_port_leaves_that_node() {
        let queue = AppId::new("queue", "default");
        let cache_app = AppId::new("cache", "default");
        let queue_spec = host_app(6379, 1);
        let cache_spec = host_app(6379, 1);
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(queue.clone(), placed_on(&queue_spec, &["n1"]));
        desired
            .scheduling
            .insert(cache_app.clone(), placed_on(&cache_spec, &["n1"]));
        desired.apps.insert(queue.clone(), queue_spec);
        desired.apps.insert(cache_app.clone(), cache_spec);

        let plan = host_pass(&desired, &["n1", "n2"], &[("n1", &queue, 6379)]);

        assert_eq!(decided(&plan, &cache_app), Some(vec!["n2"]));
        assert_eq!(decided(&plan, &queue), None);

        // With nowhere else to go it waits, and isn't left committed where
        // it can't start.
        let plan = host_pass(&desired, &["n1"], &[("n1", &queue, 6379)]);
        assert_eq!(decided(&plan, &cache_app), Some(vec![]));
        assert_eq!(
            plan.unschedulable.get(&cache_app),
            Some(&Unschedulable {
                placed: 0,
                wanted: 1,
                reason: UnplacedReason::HostPortTaken,
            })
        );
    }

    /// #2611 review: an image app with two replicas on one node becomes an
    /// `exec` app with a port. Only one of them can bind it there: the
    /// lower ordinal stays and the other moves to a free node.
    #[test]
    fn an_image_app_turned_host_app_unstacks_its_replicas() {
        let web = AppId::new("web", "default");
        let spec = host_app(8080, 3);
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(web.clone(), placed_on(&spec, &["n1", "n1", "n2"]));
        desired.apps.insert(web.clone(), spec);

        let plan = host_pass(&desired, &["n1", "n2", "n3"], &[]);

        let decision = plan
            .decisions
            .iter()
            .find(|decision| decision.app_id == web)
            .expect("web is re-planned");
        let placed: Vec<(u32, &str)> = decision
            .placements
            .iter()
            .map(|p| (p.ordinal, p.node_id.0.as_str()))
            .collect();
        assert_eq!(placed, [(0, "n1"), (1, "n3"), (2, "n2")]);
        assert!(plan.unschedulable.is_empty(), "{:?}", plan.unschedulable);
    }

    /// #2611 review: a host app with no port gains one while two of its
    /// replicas share a node, in a cluster with no free node. The extra
    /// replica is retired and waits, rather than failing to bind for good.
    #[test]
    fn a_host_app_gaining_a_port_retires_a_stacked_replica_it_cannot_move() {
        let web = AppId::new("web", "default");
        let spec = host_app(8080, 3);
        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(web.clone(), placed_on(&spec, &["n1", "n1", "n2"]));
        desired.apps.insert(web.clone(), spec);

        let plan = host_pass(&desired, &["n1", "n2"], &[]);

        let mut nodes = decided(&plan, &web).expect("web is re-planned");
        nodes.sort_unstable();
        assert_eq!(nodes, ["n1", "n2"]);
        assert_eq!(
            plan.unschedulable.get(&web),
            Some(&Unschedulable {
                placed: 2,
                wanted: 3,
                reason: UnplacedReason::HostPortTaken,
            })
        );
    }

    /// #2611 review: a host daemon set and a fixed host app on one port.
    /// Whichever holds a node first keeps it; the other never lands there.
    #[test]
    fn a_daemon_set_and_a_fixed_app_on_one_port_share_no_node() {
        let web = AppId::new("web", "default");
        let agent = AppId::new("agent", "system");
        let mut daemon = host_app(9100, 1);
        daemon.replicas = Replicas::DaemonSet;

        let mut desired = DesiredState::default();
        let web_spec = host_app(9100, 1);
        desired
            .scheduling
            .insert(web.clone(), placed_on(&web_spec, &["n1"]));
        desired.apps.insert(web.clone(), web_spec);
        desired.apps.insert(agent.clone(), daemon.clone());
        let plan = host_pass(&desired, &["n1", "n2", "n3"], &[]);
        let mut daemons = decided(&plan, &agent).expect("the daemon set is placed");
        daemons.sort_unstable();
        assert_eq!(daemons, ["n2", "n3"]);
        assert_eq!(decided(&plan, &web), None);

        let mut desired = DesiredState::default();
        desired
            .scheduling
            .insert(agent.clone(), placed_on(&daemon, &["n1", "n2"]));
        desired.apps.insert(agent.clone(), daemon);
        desired.apps.insert(web.clone(), host_app(9100, 2));
        let plan = host_pass(&desired, &["n1", "n2", "n3"], &[]);
        assert_eq!(decided(&plan, &web), Some(vec!["n3"]));
        assert_eq!(
            plan.unschedulable.get(&web),
            Some(&Unschedulable {
                placed: 1,
                wanted: 2,
                reason: UnplacedReason::HostPortTaken,
            })
        );
    }

    /// #2611 review: an instance a node still reports holds its port, even
    /// when its app was deleted or moved to another port this pass: the
    /// node's allocator still has it.
    #[test]
    fn a_reported_instance_holds_its_port_after_its_app_is_gone() {
        let gone = AppId::new("old", "default");
        let web = AppId::new("web", "default");
        let mut desired = DesiredState::default();
        desired.apps.insert(web.clone(), host_app(8080, 1));

        let plan = host_pass(&desired, &["n1", "n2"], &[("n1", &gone, 8080)]);

        assert_eq!(decided(&plan, &web), Some(vec!["n2"]));
    }
}
